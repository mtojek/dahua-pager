use chrono::{Datelike, Timelike};
use embedded_graphics::pixelcolor::Rgb565;
use embedded_graphics::prelude::*;
use minifb::{CursorStyle, Key, KeyRepeat, MouseButton, MouseMode, Scale, Window, WindowOptions};
use pager_core::{Mode, Pager, Rectangle as AlarmRectangle};
use pager_dahua::{
    Camera, CameraSettings, Config, ConnectionState, DEFAULT_DEV_STORAGE_BUDGET_MB, DahuaClient,
    DetectionKind, Error as DahuaError, Event, MAX_SNAPSHOT_BYTES, Message, ScheduleSettings,
    Subscription,
};
use pager_ui::{
    AREA_COLUMNS, AREA_IMAGE_HEIGHT, AREA_IMAGE_WIDTH, AREA_ROWS, Action, AreaCamera,
    ConnectionStatus, HEIGHT, HistoryEntry, Ui, WIDTH,
};
use rand::Rng;
use std::{
    error::Error,
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc::{self, Receiver, SyncSender, TryRecvError},
    },
    time::{Duration, Instant},
};

mod framebuffer;
use framebuffer::Framebuffer;
mod device;
use device::{Device, WINDOW_HEIGHT, WINDOW_WIDTH};

mod network;
use network::NetworkPath;

mod audio;
use audio::Audio;
mod history;
use history::{EventHistory, StorageStats};

type LcdPixels = Vec<Rgb565>;
type SnapshotResult = Result<LcdPixels, DahuaError>;
type SnapshotReceiver = Receiver<SnapshotResult>;
type AlarmSnapshotResult = Result<(LcdPixels, Vec<u8>), DahuaError>;
type AlarmSnapshotResults = Receiver<(u64, AlarmSnapshotResult)>;
type AlarmSnapshotRequests = SyncSender<(u64, u32)>;
type HistorySnapshotResults = Receiver<Result<LcdPixels, String>>;

fn log(level: &str, message: impl std::fmt::Display) {
    eprintln!(
        "[{}] {level} {message}",
        chrono::Local::now().format("%Y-%m-%d %H:%M:%S%.3f")
    );
}

fn log_storage_transition(
    operation: &str,
    before: Option<StorageStats>,
    after: Result<StorageStats, Box<dyn std::error::Error>>,
) {
    match after {
        Ok(after) => {
            let change = before.map_or_else(
                || "change=unknown".to_owned(),
                |before| {
                    let delta = after.used_bytes as i128 - before.used_bytes as i128;
                    format!("change={delta:+} B")
                },
            );
            log(
                "STORAGE",
                format!(
                    "{operation}: used={:.2}/{:.2} MiB ({:.1}%), free={:.2} MiB, prune limit={:.2} MiB, until prune={:.2} MiB, {change}",
                    after.used_bytes as f64 / (1024.0 * 1024.0),
                    after.budget_bytes as f64 / (1024.0 * 1024.0),
                    after.occupancy_percent,
                    after.free_bytes as f64 / (1024.0 * 1024.0),
                    after.prune_limit_bytes as f64 / (1024.0 * 1024.0),
                    after.bytes_until_prune as f64 / (1024.0 * 1024.0),
                ),
            );
        }
        Err(error) => log(
            "STORAGE ERROR",
            format!("{operation}: could not read usage: {error}"),
        ),
    }
}

fn local_minute_of_day() -> u16 {
    let now = chrono::Local::now();
    (now.hour() * 60 + now.minute()) as u16
}

fn local_minute_key() -> i64 {
    let now = chrono::Local::now();
    i64::from(now.date_naive().num_days_from_ce()) * 1440
        + i64::from(now.hour() * 60 + now.minute())
}

fn scheduled_mode_at(schedule: &ScheduleSettings, minute: u16) -> Option<Mode> {
    schedule.mode_at_minute(minute).map(|mode| match mode {
        pager_dahua::ScheduledMode::Armed => Mode::Armed,
        pager_dahua::ScheduledMode::Disarmed => Mode::Disarmed,
    })
}

fn scheduled_transition_at(schedule: &ScheduleSettings, minute: u16) -> Option<Mode> {
    schedule
        .transition_at_minute(minute)
        .map(|mode| match mode {
            pager_dahua::ScheduledMode::Armed => Mode::Armed,
            pager_dahua::ScheduledMode::Disarmed => Mode::Disarmed,
        })
}

fn save_schedule(
    config_path: &str,
    ui: &mut Ui,
    schedule: &mut ScheduleSettings,
    pager: &mut Pager,
    last_schedule_minute: &mut i64,
    file_io_active: Arc<AtomicUsize>,
) {
    if !ui.schedule_values_valid() {
        ui.schedule_save_failed(true);
        return;
    }
    let (
        auto_arm_enabled,
        auto_arm_hour,
        auto_arm_minute,
        auto_disarm_enabled,
        auto_disarm_hour,
        auto_disarm_minute,
    ) = ui.schedule_values();
    let next = ScheduleSettings {
        auto_arm_enabled,
        auto_arm_hour,
        auto_arm_minute,
        auto_disarm_enabled,
        auto_disarm_hour,
        auto_disarm_minute,
    };
    let _activity = FileIoActivity::begin(file_io_active);
    match Config::save_schedule(config_path, &next) {
        Ok(()) => {
            *schedule = next;
            ui.schedule_save_completed();
            log(
                "SCHEDULE",
                format!(
                    "saved auto-arm={} {:02}:{:02}, auto-disarm={} {:02}:{:02}",
                    schedule.auto_arm_enabled,
                    schedule.auto_arm_hour,
                    schedule.auto_arm_minute,
                    schedule.auto_disarm_enabled,
                    schedule.auto_disarm_hour,
                    schedule.auto_disarm_minute,
                ),
            );
            if let Some(mode) = scheduled_mode_at(schedule, local_minute_of_day())
                && pager.mode != mode
            {
                log(
                    "MODE",
                    format!("{:?} -> {:?} (schedule saved)", pager.mode, mode),
                );
                pager.set_mode(mode);
            }
            *last_schedule_minute = local_minute_key();
        }
        Err(error) => {
            ui.schedule_save_failed(false);
            log(
                "SCHEDULE ERROR",
                format!("could not save schedule: {error}"),
            );
        }
    }
}

struct FileIoActivity(Arc<AtomicUsize>);

impl FileIoActivity {
    fn begin(active: Arc<AtomicUsize>) -> Self {
        active.fetch_add(1, Ordering::Relaxed);
        Self(active)
    }
}

impl Drop for FileIoActivity {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

fn apply_ui_action(ui: &mut Ui, pager: &mut Pager, action: Action) {
    let previous_screen = ui.screen;
    let previous_mode = pager.mode;
    let previous_asleep = ui.is_asleep();
    let pending_before = pager
        .alarms
        .iter()
        .filter(|alarm| !alarm.acknowledged)
        .count();
    ui.apply(action, pager);
    if previous_screen != ui.screen {
        log(
            "UI",
            format!("screen {previous_screen:?} -> {:?}", ui.screen),
        );
    }
    if previous_mode != pager.mode {
        log("MODE", format!("{previous_mode:?} -> {:?}", pager.mode));
    }
    if previous_asleep != ui.is_asleep() {
        log(
            "UI",
            if ui.is_asleep() {
                "LCD sleeping"
            } else {
                "LCD awake"
            },
        );
    }
    if action == Action::Acknowledge {
        let pending_after = pager
            .alarms
            .iter()
            .filter(|alarm| !alarm.acknowledged)
            .count();
        log(
            "ALARM",
            format!(
                "ACK acknowledged {pending_before} alarm(s); pending={pending_after}; mode={:?}",
                pager.mode
            ),
        );
    }
    log("INPUT", format!("action={action:?}"));
}

fn preview(path: &str) -> Result<(), Box<dyn Error>> {
    let mut frame = Framebuffer::new(WIDTH as usize, HEIGHT as usize);
    Ui::default().render(
        &mut frame,
        &Pager::default(),
        ConnectionStatus::Connecting,
        "22:15",
    )?;
    let mut shell = Framebuffer::new(WINDOW_WIDTH, WINDOW_HEIGHT);
    Device::default().render(&mut shell, &frame, &Ui::default(), Mode::Armed, false);
    shell.save_ppm(path)?;
    Ok(())
}

fn connect(
    path: &str,
) -> (
    Option<Subscription>,
    ConnectionStatus,
    Option<NetworkPath>,
    Option<DahuaClient>,
    bool,
) {
    if !Path::new(path).exists() {
        log("NVR", "configuration file not found; running offline");
        return (None, ConnectionStatus::NoConfig, None, None, false);
    }
    log(
        "NVR",
        "loading local configuration (secrets and host are not logged)",
    );
    let config = match Config::load(path) {
        Ok(config) => config,
        Err(error) => {
            log(
                "NVR ERROR",
                format!("configuration could not be loaded: {error}"),
            );
            return (None, ConnectionStatus::ConfigError, None, None, false);
        }
    };
    let demo_mode = config.dev.demo_mode;
    if demo_mode {
        log(
            "DEMO",
            "demo_mode enabled; synthetic alarm scheduled 15 seconds after launch",
        );
    }
    let subscription = DahuaClient::new(config.nvr).and_then(|client| {
        log("NVR", "opening event subscription");
        let camera_client = client.clone();
        let monitor = NetworkPath::new(client.network_host());
        client
            .subscribe()
            .map(|subscription| (subscription, monitor, camera_client))
    });
    match subscription {
        Ok((subscription, monitor, camera_client)) => {
            log("NVR", "event subscription worker started");
            (
                Some(subscription),
                ConnectionStatus::Connecting,
                monitor,
                Some(camera_client),
                demo_mode,
            )
        }
        Err(error) => {
            log(
                "NVR ERROR",
                format!("could not start subscription: {error}"),
            );
            (None, ConnectionStatus::ConfigError, None, None, demo_mode)
        }
    }
}

fn refresh_cameras(
    client: Option<&DahuaClient>,
    config_path: &str,
) -> Option<Receiver<Result<Vec<Camera>, DahuaError>>> {
    let client = client?.clone();
    let config_path = config_path.to_owned();
    let (sender, receiver) = mpsc::channel();
    log("CAMERAS", "refresh requested from Area Settings");
    std::thread::spawn(move || {
        let result = client.cameras().and_then(|mut cameras| {
            log(
                "CAMERAS",
                format!("NVR returned {} enabled camera(s)", cameras.len()),
            );
            let saved = Config::load(&config_path)?.cameras;
            for (position, camera) in cameras.iter_mut().enumerate() {
                let previous = saved
                    .iter()
                    .find(|previous| {
                        !previous.camera_id.is_empty() && previous.camera_id == camera.name
                    })
                    .or_else(|| {
                        saved
                            .get(position)
                            .filter(|previous| previous.camera_id.is_empty())
                    });
                if let Some(previous) = previous {
                    camera.area_mask = previous.decode_mask()?;
                }
            }
            let settings = cameras
                .iter()
                .map(|camera| CameraSettings::identified(&camera.name, &camera.area_mask))
                .collect::<Result<Vec<_>, _>>()?;
            Config::save_camera_settings(&config_path, &settings)?;
            Ok(cameras)
        });
        let _ = sender.send(result);
    });
    Some(receiver)
}

fn finish_camera_refresh(
    receiver: &mut Option<Receiver<Result<Vec<Camera>, DahuaError>>>,
    ui: &mut Ui,
) {
    let result = match receiver.as_ref().map(Receiver::try_recv) {
        Some(Ok(result)) => Some(result),
        Some(Err(TryRecvError::Disconnected)) => Some(Err(DahuaError::Transport)),
        Some(Err(TryRecvError::Empty)) | None => None,
    };
    if let Some(result) = result {
        *receiver = None;
        match result {
            Ok(cameras) => {
                log(
                    "CAMERAS",
                    format!(
                        "camera refresh completed: {} camera(s); names omitted from log",
                        cameras.len()
                    ),
                );
                ui.set_cameras(
                    cameras
                        .into_iter()
                        .map(|camera| {
                            let mut area = AreaCamera::new(camera.index, camera.name)
                                .with_address(camera.address);
                            for (offset, selected) in camera
                                .area_mask
                                .into_iter()
                                .take(AREA_COLUMNS * AREA_ROWS)
                                .enumerate()
                            {
                                area.mask[offset / AREA_COLUMNS][offset % AREA_COLUMNS] = selected;
                            }
                            area
                        })
                        .collect(),
                )
            }
            Err(error) => {
                log("CAMERAS ERROR", format!("refresh failed: {error}"));
                ui.fail_camera_refresh()
            }
        }
    }
}

fn decode_snapshot(jpeg: &[u8]) -> Option<Vec<Rgb565>> {
    let decoded = image::load_from_memory_with_format(jpeg, image::ImageFormat::Jpeg)
        .ok()?
        .to_rgb8();
    let resized = image::imageops::resize(
        &decoded,
        AREA_IMAGE_WIDTH,
        AREA_IMAGE_HEIGHT,
        image::imageops::FilterType::Triangle,
    );
    Some(
        resized
            .pixels()
            .map(|rgb| Rgb565::new(rgb[0] >> 3, rgb[1] >> 2, rgb[2] >> 3))
            .collect(),
    )
}

fn fetch_snapshot(client: &DahuaClient, channel: u32) -> SnapshotReceiver {
    let client = client.clone();
    let (sender, receiver) = mpsc::channel();
    std::thread::spawn(move || {
        let image = client
            .snapshot(channel)
            .and_then(|bytes| decode_snapshot(&bytes).ok_or(DahuaError::Snapshot));
        let _ = sender.send(image);
    });
    receiver
}

fn start_alarm_snapshot_worker(
    client: DahuaClient,
) -> (AlarmSnapshotRequests, AlarmSnapshotResults) {
    let (request_tx, request_rx) = mpsc::sync_channel::<(u64, u32)>(128);
    let (result_tx, result_rx) = mpsc::channel();
    std::thread::spawn(move || {
        while let Ok((sequence, channel)) = request_rx.recv() {
            log(
                "SNAPSHOT",
                format!("request started alarm={sequence} channel={channel}"),
            );
            let result = client.snapshot(channel).and_then(|jpeg| {
                decode_snapshot(&jpeg)
                    .map(|pixels| (pixels, jpeg))
                    .ok_or(DahuaError::Snapshot)
            });
            match &result {
                Ok(_) => log(
                    "SNAPSHOT",
                    format!("request completed alarm={sequence} channel={channel}"),
                ),
                Err(error) => log(
                    "SNAPSHOT ERROR",
                    format!("request failed alarm={sequence} channel={channel}: {error}"),
                ),
            }
            if result_tx.send((sequence, result)).is_err() {
                log("SNAPSHOT", "UI closed; stopping snapshot worker");
                break;
            }
        }
    });
    (request_tx, result_rx)
}

fn smart_motion_detection(event: &Event) -> Option<(Vec<AlarmRectangle>, String, DetectionKind)> {
    let (rectangles, timestamp, kind) = pager_dahua::smart_motion_detection(event)?;
    Some((
        rectangles
            .into_iter()
            .map(|rect| AlarmRectangle {
                left: rect[0],
                top: rect[1],
                right: rect[2],
                bottom: rect[3],
            })
            .collect(),
        timestamp,
        kind,
    ))
}

fn intersecting_area_rectangle(
    ui: &Ui,
    channel: u32,
    rectangles: &[AlarmRectangle],
) -> Option<AlarmRectangle> {
    if channel >= 6 {
        return None;
    }
    rectangles
        .iter()
        .copied()
        .find(|rect| ui.area_contains(channel as u8, *rect))
}

fn random_demo_detection(ui: &Ui, camera_count: usize) -> Option<(u8, AlarmRectangle)> {
    let candidates: Vec<(u8, usize, usize)> = (0..camera_count.min(6))
        .flat_map(|camera| {
            ui.selected_area_cells(camera as u8)
                .into_iter()
                .map(move |(row, col)| (camera as u8, row, col))
        })
        .collect();
    let mut rng = rand::thread_rng();
    let (camera, row, col) = *candidates.get(rng.gen_range(0..candidates.len()))?;
    let width = rng.gen_range(550_u16..=1150);
    let height = rng.gen_range(1500_u16..=2900);
    let center_x = ((col * 2 + 1) * 8192 / (AREA_COLUMNS * 2)) as u16;
    let center_y = ((row * 2 + 1) * 8192 / (AREA_ROWS * 2)) as u16;
    let left = center_x.saturating_sub(width / 2).min(8192 - width);
    let top = center_y.saturating_sub(height / 2).min(8192 - height);
    let rectangle = AlarmRectangle {
        left,
        top,
        right: left + width,
        bottom: top + height,
    };
    ui.area_contains(camera, rectangle)
        .then_some((camera, rectangle))
}

fn record_history_event(
    history: &mut EventHistory,
    ui: &mut Ui,
    timestamp: &str,
    camera: u8,
    description: &str,
) -> Option<u64> {
    let storage_before = history.storage_stats().ok();
    let camera_name = ui
        .cameras()
        .get(camera as usize)
        .map(|camera| camera.name.clone())
        .unwrap_or_else(|| format!("Camera {}", camera + 1));
    let description = description.to_owned();
    let result = history.record(
        timestamp.to_owned(),
        camera_name.clone(),
        description.clone(),
    );
    log_storage_transition(
        "event metadata write",
        storage_before,
        history.storage_stats(),
    );
    match result {
        Ok(id) => {
            ui.retain_history_ids(&history.entry_ids());
            ui.add_history_entry(HistoryEntry {
                id,
                camera_name,
                timestamp: timestamp.to_owned(),
                description,
                snapshot_file: None,
            });
            Some(id)
        }
        Err(error) => {
            ui.retain_history_ids(&history.entry_ids());
            log(
                "HISTORY ERROR",
                format!("event could not be saved: {error}"),
            );
            None
        }
    }
}

fn fail_history_snapshot(
    snapshot_history_ids: &mut std::collections::HashMap<u64, u64>,
    ui: &mut Ui,
    alarm_sequence: u64,
) {
    if let Some(history_id) = snapshot_history_ids.remove(&alarm_sequence) {
        ui.set_history_snapshot_failed(history_id);
    }
}

fn initial_areas(config_path: &str) -> Vec<AreaCamera> {
    Config::load(config_path)
        .map(|config| {
            config
                .cameras
                .into_iter()
                .enumerate()
                .map(|(index, saved)| {
                    let label = if saved.camera_id.is_empty() {
                        format!("Camera {}", index + 1)
                    } else {
                        saved.camera_id.clone()
                    };
                    let mut area = AreaCamera::new(index as u32 + 1, label);
                    if let Ok(mask) = saved.decode_mask() {
                        for (offset, selected) in mask.into_iter().enumerate() {
                            area.mask[offset / AREA_COLUMNS][offset % AREA_COLUMNS] = selected;
                        }
                    }
                    area
                })
                .collect()
        })
        .unwrap_or_default()
}

fn begin_selected_snapshot(
    client: Option<&DahuaClient>,
    ui: &mut Ui,
) -> Option<(u32, SnapshotReceiver)> {
    let index = ui.cameras().get(ui.selected_camera())?.index;
    client
        .map(|client| (index, fetch_snapshot(client, index)))
        .or_else(|| {
            ui.set_camera_image(index, None);
            None
        })
}

fn save_area_masks(config_path: &str, ui: &Ui) -> Result<(), DahuaError> {
    Config::load(config_path)?;
    let cameras = ui
        .cameras()
        .iter()
        .map(|area| {
            CameraSettings::identified(
                &area.name,
                &area
                    .mask
                    .iter()
                    .flat_map(|row| row.iter().copied())
                    .collect::<Vec<_>>(),
            )
        })
        .collect::<Result<Vec<_>, _>>()?;
    Config::save_camera_settings(config_path, &cameras)
}

fn connection_status(subscription: &Subscription) -> ConnectionStatus {
    status_from_state(subscription.state(), subscription.dropped_messages())
}

fn status_from_state(state: ConnectionState, dropped_messages: u64) -> ConnectionStatus {
    match state {
        ConnectionState::Connecting => ConnectionStatus::Connecting,
        ConnectionState::Connected if dropped_messages > 0 => ConnectionStatus::Overflow,
        ConnectionState::Connected => ConnectionStatus::Online,
        ConnectionState::Reconnecting { .. } => ConnectionStatus::RetryWaiting,
        ConnectionState::NetworkUnavailable | ConnectionState::Stopped => ConnectionStatus::Offline,
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<String> = std::env::args().collect();
    if args.iter().any(|arg| arg == "--demo") {
        return Err("--demo was removed; configure the real NVR to run the app.".into());
    }
    if args.iter().any(|arg| arg == "--check-audio") {
        let _audio = Audio::new()?;
        println!("Native audio output initialized (no sound played)");
        return Ok(());
    }
    if let Some(i) = args.iter().position(|arg| arg == "--preview") {
        return preview(args.get(i + 1).ok_or("Missing preview output path")?);
    }
    log("APP", "starting with live NVR event monitoring");
    let config_path = match args.iter().position(|arg| arg == "--config") {
        Some(i) => args.get(i + 1).ok_or("Missing config path")?.as_str(),
        None => "config.local.json",
    };
    let mut window = Window::new(
        "Dahua Pager",
        WINDOW_WIDTH,
        WINDOW_HEIGHT,
        WindowOptions {
            scale: Scale::X1,
            ..WindowOptions::default()
        },
    )?;
    window.set_target_fps(30);
    let mut frame = Framebuffer::new(WIDTH as usize, HEIGHT as usize);
    let mut pager = Pager::default();
    let mut ui = Ui::default();
    let mut device = Device::default();
    let mut shell = Framebuffer::new(WINDOW_WIDTH, WINDOW_HEIGHT);
    let initial_time = chrono::Local::now().format("%H:%M").to_string();
    ui.render(
        &mut frame,
        &pager,
        ConnectionStatus::Connecting,
        &initial_time,
    )?;
    device.render(&mut shell, &frame, &ui, pager.mode, false);
    window.update_with_buffer(&shell.pixels, WINDOW_WIDTH, WINDOW_HEIGHT)?;
    log(
        "UI",
        "initial LCD frame presented before NVR initialization",
    );
    let loaded_config = Config::load(config_path).ok();
    let storage_budget_mb = loaded_config
        .as_ref()
        .map(|config| config.dev.storage_limit_mb)
        .unwrap_or(DEFAULT_DEV_STORAGE_BUDGET_MB);
    let mut schedule = loaded_config
        .map(|config| config.schedule)
        .unwrap_or_default();
    ui.set_schedule_values((
        schedule.auto_arm_enabled,
        schedule.auto_arm_hour,
        schedule.auto_arm_minute,
        schedule.auto_disarm_enabled,
        schedule.auto_disarm_hour,
        schedule.auto_disarm_minute,
    ));
    let mut last_schedule_minute = local_minute_key();
    if let Some(mode) = scheduled_mode_at(&schedule, local_minute_of_day())
        && pager.mode != mode
    {
        log(
            "MODE",
            format!("{:?} -> {:?} (schedule startup)", pager.mode, mode),
        );
        pager.set_mode(mode);
    }
    let storage_limit_bytes = storage_budget_mb
        .saturating_mul(1024 * 1024)
        .saturating_mul(90)
        / 100;
    log(
        "STORAGE",
        format!(
            "Mac development budget={storage_budget_mb} MiB; history cap at 90% ({:.1} MiB)",
            storage_limit_bytes as f64 / (1024.0 * 1024.0)
        ),
    );
    let storage_budget_bytes = storage_budget_mb.saturating_mul(1024 * 1024);
    let mut history_store = match EventHistory::load(config_path, storage_budget_bytes) {
        Ok(history) => history,
        Err(error) => {
            log(
                "HISTORY ERROR",
                format!("could not load local history: {error}"),
            );
            EventHistory::empty(config_path, storage_budget_bytes)
        }
    };
    log_storage_transition("startup history scan", None, history_store.storage_stats());
    let file_io_active = Arc::new(AtomicUsize::new(0));
    ui.set_history(history_store.ui_entries());
    let mut lcd_down = false;
    let mut left_was_down = false;
    let mut audio = match Audio::new() {
        Ok(audio) => {
            log("AUDIO", "native output ready");
            Some(audio)
        }
        Err(error) => {
            log("AUDIO ERROR", format!("native output unavailable: {error}"));
            None
        }
    };
    let (subscription, initial_status, mut network_path, camera_client, demo_mode) =
        connect(config_path);
    ui.set_cameras(initial_areas(config_path));
    let saved_camera_count = Config::load(config_path)
        .map(|config| config.cameras.len())
        .unwrap_or(0);
    let demo_camera_count = if saved_camera_count == 0 {
        6
    } else {
        saved_camera_count.min(6)
    };
    let mut camera_refresh = None;
    let mut snapshot_receiver: Option<(u32, SnapshotReceiver)> = None;
    let (alarm_snapshot_tx, alarm_snapshot_rx) = camera_client
        .clone()
        .map(start_alarm_snapshot_worker)
        .map(|(tx, rx)| (Some(tx), Some(rx)))
        .unwrap_or((None, None));
    let mut seen_event_ids = std::collections::VecDeque::<(u32, DetectionKind, u64)>::new();
    let mut snapshot_history_ids = std::collections::HashMap::<u64, u64>::new();
    let mut history_snapshot_attempt = None;
    let mut history_snapshot_receiver: Option<(u64, HistorySnapshotResults)> = None;
    let mut previous_connection_status = initial_status;
    let mut previous_dropped_messages = 0;
    let mut previous_sounding = pager.sounding();
    let clock = Instant::now();
    let demo_alarm_deadline = Instant::now() + Duration::from_secs(15);
    let mut demo_alarm_fired = false;
    'app: while window.is_open() {
        let now = clock.elapsed().as_millis() as u64;
        pager.tick(now);
        let schedule_minute = local_minute_key();
        if schedule_minute != last_schedule_minute {
            if let Some(mode) = scheduled_transition_at(&schedule, local_minute_of_day())
                && pager.mode != mode
            {
                log(
                    "MODE",
                    format!("{:?} -> {:?} (scheduled transition)", pager.mode, mode),
                );
                pager.set_mode(mode);
            }
            last_schedule_minute = schedule_minute;
        }
        if let (Some(subscription), Some(monitor)) = (&subscription, &mut network_path) {
            monitor.poll(subscription);
        }
        let status = if let Some(subscription) = &subscription {
            for message in subscription.messages.try_iter().take(64) {
                let Message::Event(event) = message else {
                    log("NVR", "heartbeat received");
                    continue;
                };
                let event_id = event.data.get("EventID").and_then(|value| value.as_u64());
                let event_time = event
                    .data
                    .get("LocaleTime")
                    .and_then(|value| value.as_str())
                    .unwrap_or("unknown-time");
                log(
                    "NVR EVENT",
                    format!(
                        "code={} action={} channel={} event_id={event_id:?} time={event_time}",
                        event.code, event.action, event.channel
                    ),
                );
                if demo_mode
                    && matches!(
                        event.code.as_str(),
                        "SmartMotionHuman" | "SmartMotionVehicle"
                    )
                {
                    log(
                        "DEMO",
                        format!(
                            "live {} event action={} observed but suppressed in demo_mode",
                            event.code, event.action
                        ),
                    );
                    continue;
                }
                let Some((rectangles, timestamp, kind)) = smart_motion_detection(&event) else {
                    if matches!(
                        event.code.as_str(),
                        "SmartMotionHuman" | "SmartMotionVehicle"
                    ) {
                        if event.action == "Start" {
                            log(
                                "DETECTION WARNING",
                                format!(
                                    "{} Start had no valid timestamp/rectangle; ignored",
                                    event.code
                                ),
                            );
                        } else {
                            log(
                                "DETECTION",
                                format!(
                                    "{} action={} does not create a new alarm",
                                    event.code, event.action
                                ),
                            );
                        }
                    }
                    continue;
                };
                if event.channel >= 6 {
                    log(
                        "DETECTION",
                        format!(
                            "ignored {} event: unsupported channel {}",
                            kind.label(),
                            event.channel
                        ),
                    );
                    continue;
                }
                if let Some(event_id) = event_id {
                    let event_key = (event.channel, kind, event_id);
                    if seen_event_ids.contains(&event_key) {
                        log(
                            "DETECTION",
                            format!(
                                "ignored duplicate event_id={event_id} channel={}",
                                event.channel
                            ),
                        );
                        continue;
                    }
                    seen_event_ids.push_back(event_key);
                    if seen_event_ids.len() > 512 {
                        seen_event_ids.pop_front();
                    }
                }
                let object_count = rectangles.len();
                let Some(rect) = intersecting_area_rectangle(&ui, event.channel, &rectangles)
                else {
                    log(
                        "DETECTION",
                        format!(
                            "{} event ignored: no detected rectangle intersects saved area mask (channel={}, objects={})",
                            kind.label(),
                            event.channel,
                            object_count
                        ),
                    );
                    continue;
                };
                log(
                    "DETECTION",
                    format!(
                        "{} rectangle accepted channel={} rect=[{},{},{},{}] time={timestamp}",
                        kind.label(),
                        event.channel,
                        rect.left,
                        rect.top,
                        rect.right,
                        rect.bottom
                    ),
                );
                if pager.mode == Mode::Disarmed {
                    log("ALARM", "detection ignored because mode is DISARMED");
                }
                if let Some(sequence) =
                    pager.detect_with_rectangle(event.channel as u8, now, Some(rect))
                {
                    let previous_screen = ui.screen;
                    ui.sync_alarms(&pager);
                    if previous_screen != ui.screen {
                        log(
                            "UI",
                            format!("screen {previous_screen:?} -> {:?} (new alarm)", ui.screen),
                        );
                    }
                    ui.set_alarm_timestamp(sequence, timestamp.clone());
                    ui.set_alarm_description(sequence, kind.label());
                    let history_id = {
                        let _activity = FileIoActivity::begin(file_io_active.clone());
                        record_history_event(
                            &mut history_store,
                            &mut ui,
                            &timestamp,
                            event.channel as u8,
                            kind.label(),
                        )
                    };
                    if let Some(history_id) = history_id {
                        snapshot_history_ids.insert(sequence, history_id);
                    }
                    if let Some(sender) = &alarm_snapshot_tx {
                        if sender.try_send((sequence, event.channel + 1)).is_err() {
                            fail_history_snapshot(&mut snapshot_history_ids, &mut ui, sequence);
                            log(
                                "SNAPSHOT ERROR",
                                format!("queue full; snapshot unavailable for alarm={sequence}"),
                            );
                            ui.set_alarm_snapshot(sequence, None);
                        } else {
                            log(
                                "SNAPSHOT",
                                format!("queued alarm={sequence} channel={}", event.channel + 1),
                            );
                        }
                    } else {
                        fail_history_snapshot(&mut snapshot_history_ids, &mut ui, sequence);
                        log(
                            "SNAPSHOT",
                            format!("no NVR client; alarm={sequence} has no snapshot"),
                        );
                        ui.set_alarm_snapshot(sequence, None);
                    }
                    log(
                        if pager.mode == Mode::Muted {
                            "DETECTION"
                        } else {
                            "ALARM"
                        },
                        format!(
                            "{} detection recorded sequence={sequence} channel={} mode={:?}",
                            kind.label(),
                            event.channel,
                            pager.mode
                        ),
                    );
                } else if pager.mode != Mode::Disarmed {
                    log("ALARM", "alarm not created: queue full");
                }
            }
            connection_status(subscription)
        } else {
            initial_status
        };
        if demo_mode && !demo_alarm_fired && Instant::now() >= demo_alarm_deadline {
            demo_alarm_fired = true;
            if let Some((camera, rectangle)) = random_demo_detection(&ui, demo_camera_count) {
                let timestamp = chrono::Local::now().format("%Y-%m-%d %H:%M:%S").to_string();
                log(
                    "DEMO",
                    format!(
                        "firing one synthetic human alarm inside saved area: channel={camera}, rect=[{},{},{},{}]",
                        rectangle.left, rectangle.top, rectangle.right, rectangle.bottom
                    ),
                );
                if let Some(sequence) = pager.detect_with_rectangle(camera, now, Some(rectangle)) {
                    let previous_screen = ui.screen;
                    ui.sync_alarms(&pager);
                    if previous_screen != ui.screen {
                        log(
                            "UI",
                            format!("screen {previous_screen:?} -> {:?} (demo alarm)", ui.screen),
                        );
                    }
                    let history_id = {
                        let _activity = FileIoActivity::begin(file_io_active.clone());
                        record_history_event(
                            &mut history_store,
                            &mut ui,
                            &timestamp,
                            camera,
                            "Human",
                        )
                    };
                    let _ = history_id
                        .map(|history_id| snapshot_history_ids.insert(sequence, history_id));
                    ui.set_alarm_timestamp(sequence, timestamp);
                    if let Some(sender) = &alarm_snapshot_tx {
                        if sender.try_send((sequence, camera as u32 + 1)).is_ok() {
                            log(
                                "SNAPSHOT",
                                format!("queued demo alarm={sequence} channel={}", camera + 1),
                            );
                        } else {
                            fail_history_snapshot(&mut snapshot_history_ids, &mut ui, sequence);
                            log("SNAPSHOT ERROR", "demo snapshot queue is full");
                            ui.set_alarm_snapshot(sequence, None);
                        }
                    } else {
                        fail_history_snapshot(&mut snapshot_history_ids, &mut ui, sequence);
                        log("SNAPSHOT ERROR", "demo snapshot unavailable: no NVR client");
                        ui.set_alarm_snapshot(sequence, None);
                    }
                    log(
                        if pager.mode == Mode::Muted {
                            "DEMO"
                        } else {
                            "ALARM"
                        },
                        format!(
                            "demo detection recorded sequence={sequence} channel={camera} mode={:?}",
                            pager.mode
                        ),
                    );
                } else {
                    log(
                        "DEMO",
                        format!("synthetic alarm was rejected in mode {:?}", pager.mode),
                    );
                }
            } else {
                log(
                    "DEMO",
                    "no alarm: configure at least one selected area in Area Settings",
                );
            }
        }
        if status != previous_connection_status {
            log(
                "NVR STATUS",
                format!("{previous_connection_status:?} -> {status:?}"),
            );
            previous_connection_status = status;
        }
        if let Some(subscription) = &subscription {
            let dropped = subscription.dropped_messages();
            if dropped != previous_dropped_messages {
                log(
                    "NVR WARNING",
                    format!(
                        "event queue dropped {} message(s); total={dropped}",
                        dropped - previous_dropped_messages
                    ),
                );
                previous_dropped_messages = dropped;
            }
        }
        ui.sync_alarms(&pager);
        if let Some(audio) = &mut audio {
            audio.update(pager.sounding());
        }
        if previous_sounding != pager.sounding() {
            log(
                "AUDIO",
                if pager.sounding() {
                    "alarm sound started"
                } else {
                    "alarm sound stopped"
                },
            );
            previous_sounding = pager.sounding();
        }
        if let Some(receiver) = &alarm_snapshot_rx {
            while let Ok((sequence, result)) = receiver.try_recv() {
                match result {
                    Ok((image, jpeg)) => {
                        if let Some(history_id) = snapshot_history_ids.remove(&sequence) {
                            let _activity = FileIoActivity::begin(file_io_active.clone());
                            let storage_before = history_store.storage_stats().ok();
                            let result = history_store.record_snapshot(history_id, &jpeg);
                            log_storage_transition(
                                "snapshot write",
                                storage_before,
                                history_store.storage_stats(),
                            );
                            ui.retain_history_ids(&history_store.entry_ids());
                            match result {
                                Ok(file_name) => {
                                    log("HISTORY", "snapshot attached to saved event");
                                    ui.set_history_snapshot_file(history_id, file_name);
                                }
                                Err(error) => {
                                    ui.set_history_snapshot_failed(history_id);
                                    log(
                                        "HISTORY ERROR",
                                        format!("snapshot could not be saved: {error}"),
                                    );
                                }
                            }
                        }
                        ui.set_alarm_snapshot(sequence, Some(image));
                    }
                    Err(error) => {
                        fail_history_snapshot(&mut snapshot_history_ids, &mut ui, sequence);
                        log(
                            "SNAPSHOT ERROR",
                            format!("alarm={sequence} result failed: {error}"),
                        );
                        ui.set_alarm_snapshot(sequence, None);
                    }
                }
            }
        }
        if let Some((history_id, receiver)) = history_snapshot_receiver.as_ref() {
            match receiver.try_recv() {
                Ok(Ok(image)) => {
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
                    }
                    history_snapshot_receiver = None;
                }
                Ok(Err(error)) => {
                    ui.set_history_snapshot_failed(*history_id);
                    log("HISTORY", format!("saved snapshot unavailable: {error}"));
                    history_snapshot_receiver = None;
                }
                Err(TryRecvError::Disconnected) => {
                    ui.set_history_snapshot_failed(*history_id);
                    history_snapshot_receiver = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        if ui.screen != pager_ui::Screen::History {
            history_snapshot_attempt = None;
        }
        if ui.screen == pager_ui::Screen::History
            && let Some((history_id, snapshot_file)) = ui
                .selected_history_entry()
                .map(|entry| (entry.id, entry.snapshot_file.clone()))
            && history_snapshot_attempt != Some(history_id)
        {
            history_snapshot_attempt = Some(history_id);
            if let Some(snapshot_file) = snapshot_file {
                match history_store.snapshot_path(&snapshot_file) {
                    Ok(path) => {
                        ui.set_history_snapshot_loading(history_id);
                        let (sender, receiver) = mpsc::channel();
                        let file_io_active = file_io_active.clone();
                        std::thread::spawn(move || {
                            let _activity = FileIoActivity::begin(file_io_active);
                            let image = std::fs::File::open(path)
                                .map_err(|error| error.to_string())
                                .and_then(|file| {
                                    pager_dahua::read_limited_bytes(file, MAX_SNAPSHOT_BYTES)
                                        .map_err(|error| match error {
                                            pager_dahua::BoundedReadError::Read => {
                                                "saved JPEG read failed".to_owned()
                                            }
                                            pager_dahua::BoundedReadError::TooLarge => {
                                                "saved JPEG exceeds the device limit".to_owned()
                                            }
                                            pager_dahua::BoundedReadError::InsufficientMemory => {
                                                "insufficient memory for saved JPEG".to_owned()
                                            }
                                        })
                                })
                                .and_then(|jpeg| {
                                    decode_snapshot(&jpeg).ok_or_else(|| "invalid JPEG".to_owned())
                                });
                            let _ = sender.send(image);
                        });
                        history_snapshot_receiver = Some((history_id, receiver));
                    }
                    Err(error) => {
                        ui.set_history_snapshot_failed(history_id);
                        log("HISTORY", format!("saved snapshot unavailable: {error}"));
                    }
                }
            } else if !ui.history_snapshot_pending(history_id) {
                ui.set_history_snapshot_failed(history_id);
            }
        }
        finish_camera_refresh(&mut camera_refresh, &mut ui);
        if let Some((index, receiver)) = snapshot_receiver.as_ref() {
            match receiver.try_recv() {
                Ok(Ok(image)) => {
                    log(
                        "SNAPSHOT",
                        format!("Area Settings snapshot ready channel={index}"),
                    );
                    ui.set_camera_image(*index, Some(image));
                    snapshot_receiver = None;
                }
                Ok(Err(error)) => {
                    log(
                        "SNAPSHOT ERROR",
                        format!("Area Settings channel={index}: {error}"),
                    );
                    ui.set_camera_image(*index, None);
                    snapshot_receiver = None;
                }
                Err(TryRecvError::Disconnected) => {
                    log(
                        "SNAPSHOT ERROR",
                        format!("Area Settings worker disconnected channel={index}"),
                    );
                    ui.set_camera_image(*index, None);
                    snapshot_receiver = None;
                }
                Err(TryRecvError::Empty) => {}
            }
        }
        for key in window.get_keys_pressed(KeyRepeat::No) {
            if ui.wake_if_asleep() {
                log("INPUT", format!("key={key:?}; LCD woke without action"));
                device.cancel_press();
                break;
            }
            if key == Key::Escape {
                log("APP", "Escape pressed; shutting down");
                break 'app;
            }
            match key {
                Key::Tab => {
                    ui.move_focus(
                        !(window.is_key_down(Key::LeftShift)
                            || window.is_key_down(Key::RightShift)),
                    );
                    log("INPUT", format!("focus -> {:?}", ui.focused_action()));
                }
                Key::Down if ui.screen == pager_ui::Screen::Schedule => {
                    ui.change_schedule_value(true);
                }
                Key::Up if ui.screen == pager_ui::Screen::Schedule => {
                    ui.change_schedule_value(false);
                }
                Key::Right if ui.screen == pager_ui::Screen::Schedule => {
                    ui.move_schedule_field(true);
                }
                Key::Left if ui.screen == pager_ui::Screen::Schedule => {
                    ui.move_schedule_field(false);
                }
                Key::Down if ui.screen == pager_ui::Screen::Settings => {
                    ui.navigate_settings(true);
                }
                Key::Up if ui.screen == pager_ui::Screen::Settings => {
                    ui.navigate_settings(false);
                }
                Key::Up if ui.screen == pager_ui::Screen::AreaCameras => {
                    apply_ui_action(&mut ui, &mut pager, Action::PreviousCamera);
                }
                Key::Down if ui.screen == pager_ui::Screen::AreaCameras => {
                    apply_ui_action(&mut ui, &mut pager, Action::NextCamera);
                }
                Key::Left
                    if matches!(
                        ui.screen,
                        pager_ui::Screen::History | pager_ui::Screen::Alarm
                    ) =>
                {
                    apply_ui_action(&mut ui, &mut pager, Action::Previous);
                }
                Key::Right
                    if matches!(
                        ui.screen,
                        pager_ui::Screen::History | pager_ui::Screen::Alarm
                    ) =>
                {
                    apply_ui_action(&mut ui, &mut pager, Action::Next);
                }
                Key::Up if ui.screen == pager_ui::Screen::AreaEditor => {
                    ui.move_area_cursor(0, -1);
                }
                Key::Down if ui.screen == pager_ui::Screen::AreaEditor => {
                    ui.move_area_cursor(0, 1);
                }
                Key::Left if ui.screen == pager_ui::Screen::AreaEditor => {
                    ui.move_area_cursor(-1, 0);
                }
                Key::Right if ui.screen == pager_ui::Screen::AreaEditor => {
                    ui.move_area_cursor(1, 0);
                }
                Key::Enter | Key::Space => {
                    if ui.screen == pager_ui::Screen::AreaEditor {
                        ui.toggle_area_cursor();
                    }
                    let action = match ui.screen {
                        pager_ui::Screen::Settings => Some(Action::OpenSelectedSetting),
                        pager_ui::Screen::Schedule => Some(Action::SaveSchedule),
                        pager_ui::Screen::AreaCameras => Some(Action::SelectAreaCamera),
                        pager_ui::Screen::AreaEditor => None,
                        _ => ui.focused_action(),
                    };
                    if let Some(action) = action {
                        let previous_screen = ui.screen;
                        apply_ui_action(&mut ui, &mut pager, action);
                        if previous_screen == pager_ui::Screen::AreaCameras
                            && ui.screen == pager_ui::Screen::AreaEditor
                        {
                            snapshot_receiver =
                                begin_selected_snapshot(camera_client.as_ref(), &mut ui);
                        }
                        if action == Action::SaveAreas {
                            let _activity = FileIoActivity::begin(file_io_active.clone());
                            if save_area_masks(config_path, &ui).is_ok() {
                                log("AREAS", "all camera masks saved to local configuration");
                                ui.save_completed();
                            } else {
                                log("AREAS ERROR", "failed to save camera masks");
                                ui.save_failed();
                            }
                        }
                        if action == Action::SaveSchedule {
                            save_schedule(
                                config_path,
                                &mut ui,
                                &mut schedule,
                                &mut pager,
                                &mut last_schedule_minute,
                                file_io_active.clone(),
                            );
                        }
                    }
                }
                Key::S => apply_ui_action(&mut ui, &mut pager, Action::Sleep),
                Key::M => apply_ui_action(&mut ui, &mut pager, Action::CycleMode),
                Key::H => apply_ui_action(&mut ui, &mut pager, Action::History),
                Key::T => apply_ui_action(&mut ui, &mut pager, Action::Settings),
                Key::Backspace | Key::C => apply_ui_action(&mut ui, &mut pager, Action::Back),
                _ => {}
            }
        }
        // minifb already returns logical, scale-adjusted coordinates.
        let point = window
            .get_mouse_pos(MouseMode::Discard)
            .map(|(x, y)| Point::new(x.floor() as i32, y.floor() as i32));
        window.set_cursor_style(if point.and_then(|p| device.hit_test(&ui, p)).is_some() {
            CursorStyle::OpenHand
        } else {
            CursorStyle::Arrow
        });
        if let Some(action) = device.pointer(&ui, window.get_mouse_down(MouseButton::Left), point) {
            let previous_screen = ui.screen;
            apply_ui_action(&mut ui, &mut pager, action);
            if previous_screen == pager_ui::Screen::AreaCameras
                && ui.screen == pager_ui::Screen::AreaEditor
            {
                snapshot_receiver = begin_selected_snapshot(camera_client.as_ref(), &mut ui);
            }
            if action == Action::SaveAreas {
                let _activity = FileIoActivity::begin(file_io_active.clone());
                if save_area_masks(config_path, &ui).is_ok() {
                    log("AREAS", "all camera masks saved to local configuration");
                    ui.save_completed();
                } else {
                    log("AREAS ERROR", "failed to save camera masks");
                    ui.save_failed();
                }
            }
            if action == Action::SaveSchedule {
                save_schedule(
                    config_path,
                    &mut ui,
                    &mut schedule,
                    &mut pager,
                    &mut last_schedule_minute,
                    file_io_active.clone(),
                );
            }
        }
        let mouse_down = window.get_mouse_down(MouseButton::Left);
        if mouse_down {
            if ui.screen == pager_ui::Screen::AreaEditor
                && let Some(point) = point
            {
                let lcd_point = point - device::LCD_ORIGIN;
                if left_was_down {
                    ui.continue_area_paint(lcd_point);
                } else {
                    ui.begin_area_paint(lcd_point);
                    log(
                        "AREAS",
                        format!(
                            "paint gesture started camera_position={}",
                            ui.selected_camera() + 1
                        ),
                    );
                }
            }
            lcd_down = point.is_some_and(|p| {
                p.x >= device::LCD_ORIGIN.x
                    && p.x < device::LCD_ORIGIN.x + WIDTH as i32
                    && p.y >= device::LCD_ORIGIN.y
                    && p.y < device::LCD_ORIGIN.y + HEIGHT as i32
            });
            left_was_down = true;
        } else if lcd_down {
            if left_was_down {
                ui.end_area_paint();
                if ui.screen == pager_ui::Screen::AreaEditor {
                    log("AREAS", "paint gesture ended");
                }
            }
            left_was_down = false;
            if let Some(p) = point {
                let lcd_point = p - device::LCD_ORIGIN;
                let previous_screen = ui.screen;
                if ui.screen != pager_ui::Screen::AreaEditor && ui.lcd_click(lcd_point, &mut pager)
                {
                    log(
                        "UI",
                        format!("LCD click opened {:?} -> {:?}", previous_screen, ui.screen),
                    );
                }
                if previous_screen == pager_ui::Screen::Settings
                    && ui.screen == pager_ui::Screen::AreaCameras
                {
                    log("UI", "Area Settings selected; refreshing camera list now");
                    ui.begin_camera_refresh();
                    if camera_refresh.is_none() {
                        camera_refresh = refresh_cameras(camera_client.as_ref(), config_path);
                    }
                    if camera_client.is_none() {
                        ui.fail_camera_refresh();
                    }
                }
                if previous_screen == pager_ui::Screen::AreaCameras
                    && ui.screen == pager_ui::Screen::AreaEditor
                {
                    snapshot_receiver = begin_selected_snapshot(camera_client.as_ref(), &mut ui);
                }
            }
            lcd_down = false;
        } else if left_was_down {
            ui.end_area_paint();
            left_was_down = false;
        }
        let time = chrono::Local::now().format("%H:%M").to_string();
        ui.render(&mut frame, &pager, status, &time)?;
        let green_led_on =
            file_io_active.load(Ordering::Relaxed) > 0 && clock.elapsed().as_millis() % 300 < 150;
        device.render(&mut shell, &frame, &ui, pager.mode, green_led_on);
        window.update_with_buffer(&shell.pixels, WINDOW_WIDTH, WINDOW_HEIGHT)?;
    }
    log("APP", "window closed; shutdown complete");
    Ok(())
}

#[cfg(test)]
mod status_tests {
    use super::*;

    #[test]
    fn snapshot_jpeg_decodes_to_exact_lcd_rgb565_dimensions() {
        let pixels = [255_u8, 0, 0, 255, 0, 0, 255, 0, 0, 255, 0, 0];
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(&pixels, 2, 2, image::ExtendedColorType::Rgb8)
            .unwrap();

        let decoded = decode_snapshot(&jpeg).unwrap();
        assert_eq!(
            decoded.len(),
            (AREA_IMAGE_WIDTH * AREA_IMAGE_HEIGHT) as usize
        );
        assert!(decoded[0].r() > 20);
        assert!(decoded[0].g() < 8);
        assert!(decoded[0].b() < 8);
    }

    #[test]
    fn invalid_jpeg_is_rejected_instead_of_becoming_an_empty_preview() {
        assert!(decode_snapshot(b"not a jpeg").is_none());
    }

    #[test]
    fn smart_motion_human_start_extracts_the_4k_camera_rectangle() {
        let event = Event {
            code: "SmartMotionHuman".into(),
            action: "Start".into(),
            channel: 2,
            data: serde_json::json!({
                "LocaleTime": "2026-10-28 19:38:27",
                "EventID": 131527,
                "object": [{"HumamID": 82251, "Rect": [3232, 1792, 4024, 4608]}]
            }),
        };
        let (rectangles, timestamp, kind) = smart_motion_detection(&event).unwrap();
        assert_eq!(
            rectangles,
            vec![AlarmRectangle {
                left: 3232,
                top: 1792,
                right: 4024,
                bottom: 4608
            }]
        );
        assert_eq!(timestamp, "2026-10-28 19:38:27");
        assert_eq!(kind, DetectionKind::Human);
    }

    #[test]
    fn smart_motion_vehicle_start_extracts_the_4k_camera_rectangle() {
        let event = Event {
            code: "SmartMotionVehicle".into(),
            action: "Start".into(),
            channel: 0,
            data: serde_json::json!({
                "LocaleTime": "2026-11-27 08:47:12",
                "EventID": 133067,
                "object": [{"VehicleID": 183262, "Rect": [5424, 64, 6504, 1232]}]
            }),
        };
        let (rectangles, timestamp, kind) = smart_motion_detection(&event).unwrap();
        assert_eq!(
            rectangles,
            vec![AlarmRectangle {
                left: 5424,
                top: 64,
                right: 6504,
                bottom: 1232
            }]
        );
        assert_eq!(timestamp, "2026-11-27 08:47:12");
        assert_eq!(kind, DetectionKind::Vehicle);
    }

    #[test]
    fn human_stop_and_invalid_geometry_do_not_create_alarm_detections() {
        let mut event = Event {
            code: "SmartMotionHuman".into(),
            action: "Stop".into(),
            channel: 2,
            data: serde_json::json!({
                "LocaleTime": "2026-10-28 19:38:37",
                "object": [{"Rect": [2856, 6144, 3848, 8096]}]
            }),
        };
        assert!(smart_motion_detection(&event).is_none());
        event.action = "Start".into();
        event.data["object"][0]["Rect"] = serde_json::json!([8000, 100, 8200, 200]);
        assert!(smart_motion_detection(&event).is_none());
    }

    #[test]
    fn demo_person_rectangle_stays_inside_nvr_coordinate_plane() {
        let mut ui = Ui::default();
        let mut cameras: Vec<_> = (1..=6)
            .map(|index| AreaCamera::new(index, format!("Camera {index}")))
            .collect();
        cameras[0].mask[0][0] = true;
        cameras[0].mask[5][12] = true;
        ui.set_cameras(cameras);
        for _ in 0..100 {
            let (camera, rect) = random_demo_detection(&ui, 6).unwrap();
            assert!(rect.left < rect.right && rect.top < rect.bottom);
            assert!(rect.right <= 8192 && rect.bottom <= 8192);
            assert!(ui.area_contains(camera, rect));
        }
    }

    #[test]
    fn event_rectangle_must_intersect_the_saved_camera_mask() {
        let mut ui = Ui::default();
        let mut cameras: Vec<_> = (1..=6)
            .map(|index| AreaCamera::new(index, format!("Camera {index}")))
            .collect();
        cameras[1].mask[3][4] = true;
        ui.set_cameras(cameras);
        let outside = AlarmRectangle {
            left: 0,
            top: 0,
            right: 100,
            bottom: 100,
        };
        let inside = AlarmRectangle {
            left: 900,
            top: 1100,
            right: 1100,
            bottom: 1400,
        };
        assert_eq!(intersecting_area_rectangle(&ui, 1, &[outside]), None);
        assert_eq!(
            intersecting_area_rectangle(&ui, 1, &[outside, inside]),
            Some(inside)
        );
        assert_eq!(intersecting_area_rectangle(&ui, 6, &[inside]), None);
    }

    /// Requires a local NVR config and the `live-nvr-tests` feature.
    #[test]
    #[cfg(feature = "live-nvr-tests")]
    fn live_nvr_snapshots_decode_for_area_editor() {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.local.json");
        let config = Config::load(config_path).unwrap();
        let client = DahuaClient::new(config.nvr).unwrap();
        let cameras = client.cameras().unwrap();
        assert!(!cameras.is_empty());
        for camera in cameras.iter().take(6) {
            let jpeg = client.snapshot(camera.index).unwrap();
            let pixels = decode_snapshot(&jpeg).expect("NVR JPEG must decode for the editor");
            assert_eq!(
                pixels.len(),
                (AREA_IMAGE_WIDTH * AREA_IMAGE_HEIGHT) as usize
            );
        }
    }

    /// Requires a local NVR config and the `live-nvr-tests` feature.
    #[test]
    #[cfg(feature = "live-nvr-tests")]
    fn live_nvr_event_stream_delivers_a_heartbeat() {
        let config_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../config.local.json");
        let config = Config::load(config_path).unwrap();
        let client = DahuaClient::new(config.nvr).unwrap();
        let mut stream = client.events().unwrap();

        for _ in 0..8 {
            match stream.next_message().unwrap() {
                Some(Message::Heartbeat) => return,
                Some(Message::Event(_)) => {}
                None => panic!("NVR event stream ended before a heartbeat"),
            }
        }
        panic!("NVR event stream did not deliver a heartbeat within eight messages");
    }

    #[test]
    fn only_fresh_connected_state_is_online_and_network_loss_takes_priority() {
        assert_eq!(
            status_from_state(ConnectionState::Connected, 0),
            ConnectionStatus::Online
        );
        assert_eq!(
            status_from_state(ConnectionState::Connected, 1),
            ConnectionStatus::Overflow
        );
        for dropped in [0, 1] {
            assert_eq!(
                status_from_state(ConnectionState::NetworkUnavailable, dropped),
                ConnectionStatus::Offline
            );
            assert_eq!(
                status_from_state(ConnectionState::Connecting, dropped),
                ConnectionStatus::Connecting
            );
            assert_eq!(
                status_from_state(ConnectionState::Stopped, dropped),
                ConnectionStatus::Offline
            );
        }
    }
}
