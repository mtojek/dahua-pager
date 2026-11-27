//! Dahua communication, independent of UI and alarm policy.
#[cfg(feature = "native")]
mod subscription;
#[cfg(feature = "native")]
use reqwest::{
    StatusCode,
    blocking::{Client, Response},
    header::{CONTENT_TYPE, WWW_AUTHENTICATE},
    redirect::Policy,
};
use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;
use std::{
    cell::Cell,
    fmt,
    io::{self, BufRead, BufReader, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
#[cfg(feature = "native")]
pub use subscription::{ConnectionState, RetryPolicy, Subscription};
#[cfg(feature = "native")]
use url::Url;

#[cfg(feature = "native")]
const EVENTS_PATH: &str = "/cgi-bin/eventManager.cgi?action=attach&codes=%5BAll%5D&heartbeat=5";
#[cfg(feature = "native")]
const SNAPSHOT_PATH: &str = "/cgi-bin/snapshot.cgi";
#[cfg(feature = "native")]
const CAMERA_LIST_PATH: &str = "/cgi-bin/LogicDeviceManager.cgi?action=getCameraAll";
#[cfg(feature = "native")]
const CHANNEL_TITLES_PATH: &str = "/cgi-bin/configManager.cgi?action=getConfig&name=ChannelTitle";

const MAX_PART: usize = 256 * 1024;
const MAX_HEADERS: usize = 16 * 1024;
pub const MAX_SNAPSHOT_BYTES: u64 = 8 * 1024 * 1024;
pub const MAX_HISTORY_METADATA_BYTES: u64 = 512 * 1024;
pub const MAX_CONFIG_BYTES: u64 = 64 * 1024;
const AREA_MASK_BITS: usize = 32 * 20;
const AREA_MASK_BYTES: usize = AREA_MASK_BITS / 8;
pub const DEFAULT_DEV_STORAGE_BUDGET_MB: u64 = 64;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoundedReadError {
    Read,
    TooLarge,
    InsufficientMemory,
}

/// Deadline measured from the most recent complete, valid stream message.
/// Partial network bytes must not keep a stale event subscription alive.
#[derive(Debug)]
pub struct MessageDeadline {
    timeout: Duration,
    deadline: Cell<Instant>,
}

impl MessageDeadline {
    pub fn new(timeout: Duration, now: Instant) -> Option<Self> {
        (!timeout.is_zero()).then(|| Self {
            timeout,
            deadline: Cell::new(now + timeout),
        })
    }

    pub fn refresh(&self, now: Instant) {
        self.deadline.set(now + self.timeout);
    }

    pub fn is_expired(&self, now: Instant) -> bool {
        now >= self.deadline.get()
    }
}

/// Read a bounded body without allowing allocation failure to abort the app.
pub fn read_limited_bytes<R: Read>(
    mut reader: R,
    limit: u64,
) -> std::result::Result<Vec<u8>, BoundedReadError> {
    let mut bytes = Vec::new();
    let mut chunk = [0_u8; 4096];
    loop {
        let count = reader
            .read(&mut chunk)
            .map_err(|_| BoundedReadError::Read)?;
        if count == 0 {
            return Ok(bytes);
        }
        if (bytes.len() as u64).saturating_add(count as u64) > limit {
            return Err(BoundedReadError::TooLarge);
        }
        bytes
            .try_reserve(count)
            .map_err(|_| BoundedReadError::InsufficientMemory)?;
        bytes.extend_from_slice(&chunk[..count]);
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Error {
    Config,
    ConfigIo(&'static str, io::ErrorKind),
    Transport,
    HeartbeatTimeout,
    Authentication,
    Http(u16),
    Protocol,
    Truncated,
    TooLarge,
    Snapshot,
}
impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Never include URLs, credentials, raw headers or payloads in errors.
        write!(f, "Dahua communication error: {self:?}")
    }
}
impl std::error::Error for Error {}
type Result<T> = std::result::Result<T, Error>;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub schema_version: u32,
    pub nvr: NvrConfig,
    #[serde(default)]
    pub schedule: ScheduleSettings,
    pub cameras: Vec<CameraSettings>,
    #[serde(default)]
    pub dev: DevSettings,
    #[serde(default)]
    pub esp32: Esp32Settings,
}

#[derive(Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Esp32Settings {
    #[serde(default)]
    pub wifi: Option<WifiSettings>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct WifiSettings {
    pub ssid: String,
    pub password: String,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct DevSettings {
    #[serde(default)]
    pub demo_mode: bool,
    #[serde(default = "default_storage_limit_mb")]
    pub storage_limit_mb: u64,
}

impl Default for DevSettings {
    fn default() -> Self {
        Self {
            demo_mode: false,
            storage_limit_mb: default_storage_limit_mb(),
        }
    }
}

fn default_storage_limit_mb() -> u64 {
    DEFAULT_DEV_STORAGE_BUDGET_MB
}

#[derive(Clone, Debug, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ScheduleSettings {
    #[serde(default)]
    pub auto_arm_enabled: bool,
    #[serde(default = "default_arm_hour")]
    pub auto_arm_hour: u8,
    #[serde(default)]
    pub auto_arm_minute: u8,
    #[serde(default)]
    pub auto_disarm_enabled: bool,
    #[serde(default = "default_disarm_hour")]
    pub auto_disarm_hour: u8,
    #[serde(default)]
    pub auto_disarm_minute: u8,
}

impl Default for ScheduleSettings {
    fn default() -> Self {
        Self {
            auto_arm_enabled: false,
            auto_arm_hour: default_arm_hour(),
            auto_arm_minute: 0,
            auto_disarm_enabled: false,
            auto_disarm_hour: default_disarm_hour(),
            auto_disarm_minute: 0,
        }
    }
}

impl ScheduleSettings {
    pub fn is_valid(&self) -> bool {
        self.auto_arm_hour < 24
            && self.auto_arm_minute < 60
            && self.auto_disarm_hour < 24
            && self.auto_disarm_minute < 60
            && !(self.auto_arm_enabled
                && self.auto_disarm_enabled
                && self.auto_arm_hour == self.auto_disarm_hour
                && self.auto_arm_minute == self.auto_disarm_minute)
    }

    pub fn mode_at_minute(&self, minute: u16) -> Option<ScheduledMode> {
        if minute >= 1_440 {
            return None;
        }
        let arm = self
            .auto_arm_enabled
            .then_some(u16::from(self.auto_arm_hour) * 60 + u16::from(self.auto_arm_minute));
        let disarm = self
            .auto_disarm_enabled
            .then_some(u16::from(self.auto_disarm_hour) * 60 + u16::from(self.auto_disarm_minute));
        match (arm, disarm) {
            (Some(arm), Some(disarm)) if arm < disarm => Some(if (arm..disarm).contains(&minute) {
                ScheduledMode::Armed
            } else {
                ScheduledMode::Disarmed
            }),
            (Some(arm), Some(disarm)) if arm > disarm => {
                Some(if minute >= arm || minute < disarm {
                    ScheduledMode::Armed
                } else {
                    ScheduledMode::Disarmed
                })
            }
            (Some(_), Some(_)) => None,
            (Some(arm), None) => (minute >= arm).then_some(ScheduledMode::Armed),
            (None, Some(disarm)) => (minute >= disarm).then_some(ScheduledMode::Disarmed),
            (None, None) => None,
        }
    }

    pub fn transition_at_minute(&self, minute: u16) -> Option<ScheduledMode> {
        if self.auto_arm_enabled
            && minute == u16::from(self.auto_arm_hour) * 60 + u16::from(self.auto_arm_minute)
        {
            Some(ScheduledMode::Armed)
        } else if self.auto_disarm_enabled
            && minute == u16::from(self.auto_disarm_hour) * 60 + u16::from(self.auto_disarm_minute)
        {
            Some(ScheduledMode::Disarmed)
        } else {
            None
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ScheduledMode {
    Armed,
    Disarmed,
}

fn default_arm_hour() -> u8 {
    22
}

fn default_disarm_hour() -> u8 {
    7
}
#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct NvrConfig {
    pub base_url: String,
    pub username: String,
    pub password: String,
    pub auth: Auth,
    pub connect_timeout_secs: u64,
    pub session_timeout_secs: u64,
    pub tls_insecure: bool,
}
#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    Digest,
    Basic,
}
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct Camera {
    pub index: u32,
    pub name: String,
    pub address: String,
    pub area_mask: Vec<bool>,
}
impl Camera {
    pub fn event_index(&self) -> Result<u32> {
        self.index.checked_sub(1).ok_or(Error::Config)
    }
}

/// Persisted camera identity and area settings. `camera_id` comes from the
/// NVR's unique Name field; channel index and IP address remain runtime-only.
/// The 640 row-major mask bits are packed LSB-first into 80 bytes as hex.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct CameraSettings {
    pub camera_id: String,
    pub area_mask: String,
}

impl CameraSettings {
    pub fn from_mask(mask: &[bool]) -> Result<Self> {
        Self::identified("", mask)
    }

    pub fn identified(camera_id: impl Into<String>, mask: &[bool]) -> Result<Self> {
        if mask.len() != AREA_MASK_BITS {
            return Err(Error::Config);
        }
        let mut bytes = [0_u8; AREA_MASK_BYTES];
        for (index, selected) in mask.iter().enumerate() {
            if *selected {
                bytes[index / 8] |= 1 << (index % 8);
            }
        }
        let mut area_mask = String::with_capacity(AREA_MASK_BYTES * 2);
        const HEX: &[u8; 16] = b"0123456789abcdef";
        for byte in bytes {
            area_mask.push(HEX[(byte >> 4) as usize] as char);
            area_mask.push(HEX[(byte & 0x0f) as usize] as char);
        }
        Ok(Self {
            camera_id: camera_id.into(),
            area_mask,
        })
    }

    pub fn decode_mask(&self) -> Result<Vec<bool>> {
        let encoded = self.area_mask.as_str();
        if encoded.len() != AREA_MASK_BYTES * 2 {
            return Err(Error::Config);
        }
        let mut mask = Vec::with_capacity(AREA_MASK_BITS);
        for pair in encoded.as_bytes().as_chunks::<2>().0 {
            let pair = std::str::from_utf8(pair).map_err(|_| Error::Config)?;
            let byte = u8::from_str_radix(pair, 16).map_err(|_| Error::Config)?;
            for bit in 0..8 {
                mask.push(byte & (1 << bit) != 0);
            }
        }
        Ok(mask)
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CameraSettingsInput {
    #[serde(default)]
    camera_id: String,
    area_mask: String,
}

impl<'de> Deserialize<'de> for CameraSettings {
    fn deserialize<D>(deserializer: D) -> std::result::Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let input = CameraSettingsInput::deserialize(deserializer)?;
        let settings = Self {
            camera_id: input.camera_id,
            area_mask: input.area_mask,
        };
        settings.decode_mask().map_err(serde::de::Error::custom)?;
        Ok(settings)
    }
}

impl Config {
    pub fn load(path: impl AsRef<Path>) -> Result<Self> {
        let path = path.as_ref();
        match Self::read_validated(path) {
            Ok(config) => {
                // A backup left after a successful replacement is stale now.
                let _ = std::fs::remove_file(sidecar_path(path, "bak"));
                Ok(config)
            }
            Err(primary_error) => {
                let backup = sidecar_path(path, "bak");
                let config = Self::read_validated(&backup).map_err(|_| primary_error)?;
                if path.exists() {
                    std::fs::remove_file(path).map_err(|_| Error::Config)?;
                }
                std::fs::rename(&backup, path).map_err(|_| Error::Config)?;
                Ok(config)
            }
        }
    }

    fn read_validated(path: &Path) -> Result<Self> {
        let file = std::fs::File::open(path).map_err(|_| Error::Config)?;
        let bytes = read_limited_bytes(file, MAX_CONFIG_BYTES).map_err(|_| Error::Config)?;
        let config: Self = serde_json::from_slice(&bytes).map_err(|_| Error::Config)?;
        config.validate()?;
        Ok(config)
    }

    /// Save a validated configuration without relying on FAT rename-overwrite behavior.
    pub fn save(path: impl AsRef<Path>, config: &Self) -> Result<()> {
        config.validate()?;
        let encoded = serde_json::to_vec_pretty(config).map_err(|_| Error::Config)?;
        if encoded.len() as u64 > MAX_CONFIG_BYTES {
            return Err(Error::Config);
        }
        let path = path.as_ref();

        // Recover an interrupted previous save before starting another one.
        let backup = sidecar_path(path, "bak");
        if backup.exists() && !path.exists() {
            let _ = Self::load(path)?;
        }

        let existing_metadata = if path.exists() {
            Self::read_validated(path)?;
            Some(
                std::fs::metadata(path)
                    .map_err(|error| Error::ConfigIo("inspect existing config", error.kind()))?,
            )
        } else {
            None
        };

        if backup.exists() {
            std::fs::remove_file(&backup)
                .map_err(|error| Error::ConfigIo("remove stale config backup", error.kind()))?;
        }

        let temporary = sidecar_path(path, &format!("{}.tmp", std::process::id()));
        match std::fs::remove_file(&temporary) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                return Err(Error::ConfigIo(
                    "remove stale config temporary file",
                    error.kind(),
                ));
            }
        }
        let write_result = (|| {
            let mut file = std::fs::File::create(&temporary)
                .map_err(|error| Error::ConfigIo("create config temporary file", error.kind()))?;
            #[cfg(not(target_os = "espidf"))]
            if let Some(metadata) = &existing_metadata {
                file.set_permissions(metadata.permissions())
                    .map_err(|error| {
                        Error::ConfigIo("set config temporary file permissions", error.kind())
                    })?;
            }
            file.write_all(&encoded)
                .map_err(|error| Error::ConfigIo("write config temporary file", error.kind()))?;
            file.sync_all()
                .map_err(|error| Error::ConfigIo("sync config temporary file", error.kind()))
        })();
        if let Err(error) = write_result {
            let _ = std::fs::remove_file(&temporary);
            return Err(error);
        }

        if existing_metadata.is_some()
            && let Err(error) = std::fs::rename(path, &backup)
        {
            let _ = std::fs::remove_file(&temporary);
            return Err(Error::ConfigIo(
                "move current config to backup",
                error.kind(),
            ));
        }

        if let Err(error) = std::fs::rename(&temporary, path) {
            let _ = std::fs::remove_file(&temporary);
            if existing_metadata.is_some()
                && let Err(restore_error) = std::fs::rename(&backup, path)
            {
                // Keep the backup intact so load() can recover it after restart.
                return Err(Error::ConfigIo(
                    "replace config and restore backup",
                    restore_error.kind(),
                ));
            }
            return Err(Error::ConfigIo(
                "replace config with temporary file",
                error.kind(),
            ));
        }

        if existing_metadata.is_some() {
            let _ = std::fs::remove_file(backup);
        }
        Ok(())
    }
    pub fn validate(&self) -> Result<()> {
        if self.schema_version != 1
            || self.nvr.username.is_empty()
            || self.nvr.password.is_empty()
            || self.nvr.connect_timeout_secs == 0
            || self.nvr.session_timeout_secs == 0
            || self.dev.storage_limit_mb == 0
            || !self.schedule.is_valid()
        {
            return Err(Error::Config);
        }
        validate_base_url(&self.nvr.base_url)?;
        for camera in &self.cameras {
            camera.decode_mask()?;
        }
        Ok(())
    }

    /// Replaces positional area settings atomically while preserving local config permissions.
    pub fn save_camera_settings(path: impl AsRef<Path>, cameras: &[CameraSettings]) -> Result<()> {
        let path = path.as_ref();
        let current = Self::load(path)?;
        let updated = Self {
            schema_version: current.schema_version,
            nvr: current.nvr,
            cameras: cameras.to_vec(),
            dev: current.dev,
            schedule: current.schedule,
            esp32: current.esp32,
        };
        Self::save_updated(path, &updated)
    }

    pub fn save_schedule(path: impl AsRef<Path>, schedule: &ScheduleSettings) -> Result<()> {
        if !schedule.is_valid() {
            return Err(Error::Config);
        }
        let path = path.as_ref();
        let current = Self::load(path)?;
        let updated = Self {
            schema_version: current.schema_version,
            nvr: current.nvr,
            cameras: current.cameras,
            dev: current.dev,
            schedule: schedule.clone(),
            esp32: current.esp32,
        };
        Self::save_updated(path, &updated)
    }

    fn save_updated(path: &Path, updated: &Self) -> Result<()> {
        Self::save(path, updated)
    }
}

fn sidecar_path(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(format!(".{suffix}"));
    path.parent().unwrap_or_else(|| Path::new(".")).join(name)
}
fn validate_base_url(value: &str) -> Result<()> {
    let (scheme, remainder) = value.split_once("://").ok_or(Error::Config)?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(Error::Config);
    }
    let authority = remainder.strip_suffix('/').unwrap_or(remainder);
    if authority.is_empty()
        || authority.contains(['/', '?', '#', '@'])
        || authority
            .bytes()
            .any(|byte| byte.is_ascii_whitespace() || byte.is_ascii_control())
    {
        return Err(Error::Config);
    }

    let (host, port, is_ipv6) = if let Some(bracketed) = authority.strip_prefix('[') {
        let (address, suffix) = bracketed.split_once(']').ok_or(Error::Config)?;
        address
            .parse::<std::net::Ipv6Addr>()
            .map_err(|_| Error::Config)?;
        let port = if suffix.is_empty() {
            None
        } else {
            Some(suffix.strip_prefix(':').ok_or(Error::Config)?)
        };
        (address, port, true)
    } else {
        match authority.rsplit_once(':') {
            Some((host, port)) if !host.contains(':') => (host, Some(port), false),
            Some(_) => return Err(Error::Config),
            None => (authority, None, false),
        }
    };

    if host.is_empty()
        || (!is_ipv6
            && host
                .bytes()
                .any(|byte| !(byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))))
    {
        return Err(Error::Config);
    }
    if let Some(port) = port {
        if port.is_empty() || !port.bytes().all(|byte| byte.is_ascii_digit()) {
            return Err(Error::Config);
        }
        port.parse::<u16>().map_err(|_| Error::Config)?;
    }
    Ok(())
}

#[cfg(feature = "native")]
fn base_url(value: &str) -> Result<Url> {
    validate_base_url(value)?;
    let url = Url::parse(value).map_err(|_| Error::Config)?;
    Ok(url)
}

#[derive(Debug, PartialEq)]
pub struct Event {
    pub code: String,
    pub action: String,
    pub channel: u32,
    pub data: Value,
}
#[derive(Debug, PartialEq)]
pub enum Message {
    Heartbeat,
    Event(Event),
}

/// Extract the NVR event timestamp as Unix milliseconds, if it is valid.
/// `UTC` is preferred because it can include fractional seconds; `RealUTC` is
/// the integer-second fallback present on some Dahua event types.
pub fn event_timestamp_utc_ms(event: &Event) -> Option<u64> {
    event
        .data
        .get("UTC")
        .and_then(Value::as_f64)
        .filter(|timestamp| timestamp.is_finite() && *timestamp > 0.0)
        .and_then(|timestamp| {
            let millis = timestamp * 1_000.0;
            (millis < u64::MAX as f64).then_some(millis as u64)
        })
        .or_else(|| {
            event
                .data
                .get("RealUTC")
                .and_then(Value::as_u64)
                .filter(|timestamp| *timestamp > 0)
                .and_then(|timestamp| timestamp.checked_mul(1_000))
        })
}

pub fn parse_message(bytes: &[u8]) -> Result<Message> {
    let text = std::str::from_utf8(bytes)
        .map_err(|_| Error::Protocol)?
        .trim();
    if text == "Heartbeat" {
        return Ok(Message::Heartbeat);
    }
    let (fields, data) = match text.split_once(";data=") {
        Some((fields, json)) => (
            fields,
            serde_json::from_str(json).map_err(|_| Error::Protocol)?,
        ),
        None => (text, Value::Null),
    };
    let (mut code, mut action, mut channel) = (None, None, None);
    for field in fields.split(';') {
        let (key, value) = field.split_once('=').ok_or(Error::Protocol)?;
        match key {
            "Code" if code.is_none() && !value.is_empty() => code = Some(value.to_owned()),
            "action" if action.is_none() && !value.is_empty() => action = Some(value.to_owned()),
            "index" if channel.is_none() => {
                channel = Some(value.parse().map_err(|_| Error::Protocol)?)
            }
            _ => return Err(Error::Protocol),
        }
    }
    Ok(Message::Event(Event {
        code: code.ok_or(Error::Protocol)?,
        action: action.ok_or(Error::Protocol)?,
        channel: channel.ok_or(Error::Protocol)?,
        data,
    }))
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum DetectionKind {
    Human,
    Vehicle,
}

impl DetectionKind {
    pub const fn label(self) -> &'static str {
        match self {
            Self::Human => "Human",
            Self::Vehicle => "Vehicle",
        }
    }
}

/// Extract validated 4K human or vehicle rectangles from a Dahua smart-motion
/// Start event. Coordinates use the recorder's 0..8192 plane; Stop and
/// malformed events are intentionally ignored.
pub fn smart_motion_detection(event: &Event) -> Option<(Vec<[u16; 4]>, String, DetectionKind)> {
    let kind = match event.code.as_str() {
        "SmartMotionHuman" => DetectionKind::Human,
        "SmartMotionVehicle" => DetectionKind::Vehicle,
        _ => return None,
    };
    if event.action != "Start" {
        return None;
    }
    let timestamp = event.data.get("LocaleTime")?.as_str()?.to_owned();
    let objects = event.data.get("object")?.as_array()?;
    let rectangles = objects
        .iter()
        .filter_map(|object| {
            let coordinates = object.get("Rect")?.as_array()?;
            if coordinates.len() != 4 {
                return None;
            }
            let values: Vec<u16> = coordinates
                .iter()
                .map(|value| u16::try_from(value.as_u64()?).ok())
                .collect::<Option<_>>()?;
            let rect: [u16; 4] = values.try_into().ok()?;
            (rect[0] < rect[2] && rect[1] < rect[3] && rect[2] <= 8192 && rect[3] <= 8192)
                .then_some(rect)
        })
        .collect::<Vec<_>>();
    (!rectangles.is_empty()).then_some((rectangles, timestamp, kind))
}

/// Compatibility helper for callers interested only in human detection.
pub fn human_detection(event: &Event) -> Option<(Vec<[u16; 4]>, String)> {
    let (rectangles, timestamp, kind) = smart_motion_detection(event)?;
    (kind == DetectionKind::Human).then_some((rectangles, timestamp))
}

/// HTTP transfer decoding is handled by reqwest. This parses the MIME parts only.
pub struct MultipartReader<R: Read> {
    reader: BufReader<R>,
    boundary: String,
    ended: bool,
}

/// Extract and validate the boundary from a Dahua multipart event response.
pub fn parse_event_multipart_boundary(content_type: &str) -> Result<String> {
    let mut parts = content_type.split(';');
    if !parts
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("multipart/x-mixed-replace")
    {
        return Err(Error::Protocol);
    }
    let mut boundary = None;
    for part in parts {
        if let Some((key, value)) = part.trim().split_once('=') {
            if !key.eq_ignore_ascii_case("boundary") {
                continue;
            }
            if boundary.is_some() {
                return Err(Error::Protocol);
            }
            boundary = Some(value.trim().trim_matches('"').to_owned());
        }
    }
    let boundary = boundary.ok_or(Error::Protocol)?;
    MultipartReader::new(io::empty(), &boundary).map_err(|_| Error::Protocol)?;
    Ok(boundary)
}

/// Build a Basic authentication value without exposing the credentials in errors.
pub fn basic_authorization_header_value(username: &str, password: &str) -> String {
    const TABLE: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = format!("{username}:{password}");
    let bytes = input.as_bytes();
    let mut encoded = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let a = chunk[0];
        let b = *chunk.get(1).unwrap_or(&0);
        let c = *chunk.get(2).unwrap_or(&0);
        encoded.push(TABLE[(a >> 2) as usize] as char);
        encoded.push(TABLE[(((a & 3) << 4) | (b >> 4)) as usize] as char);
        encoded.push(if chunk.len() > 1 {
            TABLE[(((b & 15) << 2) | (c >> 6)) as usize] as char
        } else {
            '='
        });
        encoded.push(if chunk.len() > 2 {
            TABLE[(c & 63) as usize] as char
        } else {
            '='
        });
    }
    format!("Basic {encoded}")
}

impl<R: Read> MultipartReader<R> {
    pub fn new(reader: R, boundary: &str) -> Result<Self> {
        if boundary.is_empty()
            || boundary.len() > 70
            || !boundary.bytes().all(|c| c.is_ascii_graphic() && c != b'"')
        {
            return Err(Error::Protocol);
        }
        Ok(Self {
            reader: BufReader::new(reader),
            boundary: format!("--{boundary}"),
            ended: false,
        })
    }
    fn line(&mut self, budget: &mut usize) -> Result<Option<String>> {
        let mut bytes = Vec::new();
        let count = self
            .reader
            .by_ref()
            .take((*budget + 1) as u64)
            .read_until(b'\n', &mut bytes)
            .map_err(map_io)?;
        if count > *budget {
            return Err(Error::TooLarge);
        }
        *budget -= count;
        if count == 0 {
            return Ok(None);
        }
        if !bytes.ends_with(b"\n") {
            return Err(Error::Truncated);
        }
        let line = std::str::from_utf8(&bytes).map_err(|_| Error::Protocol)?;
        Ok(Some(line.trim_end_matches(['\r', '\n']).to_owned()))
    }
    pub fn next_message(&mut self) -> Result<Option<Message>> {
        if self.ended {
            return Ok(None);
        }
        let mut budget = MAX_HEADERS;
        let boundary = loop {
            let line = self.line(&mut budget)?.ok_or(Error::Truncated)?;
            if !line.is_empty() {
                break line;
            }
        };
        if boundary == format!("{}--", self.boundary) {
            self.ended = true;
            return Ok(None);
        }
        if boundary != self.boundary {
            return Err(Error::Protocol);
        }
        let mut length = None;
        loop {
            let line = self.line(&mut budget)?.ok_or(Error::Truncated)?;
            if line.is_empty() {
                break;
            }
            let (key, value) = line.split_once(':').ok_or(Error::Protocol)?;
            if key.eq_ignore_ascii_case("Content-Length") {
                if length.is_some() {
                    return Err(Error::Protocol);
                }
                let value: usize = value.trim().parse().map_err(|_| Error::Protocol)?;
                if value == 0 || value > MAX_PART {
                    return Err(Error::TooLarge);
                }
                length = Some(value);
            }
        }
        let mut bytes = vec![0; length.ok_or(Error::Protocol)?];
        self.reader.read_exact(&mut bytes).map_err(map_io)?;
        Ok(Some(parse_message(&bytes)?))
    }
}
fn map_io(error: io::Error) -> Error {
    if error.kind() == io::ErrorKind::UnexpectedEof {
        Error::Truncated
    } else {
        Error::Transport
    }
}

#[cfg(feature = "native")]
#[derive(Clone)]
pub struct DahuaClient {
    client: Client,
    stream_client: reqwest::Client,
    config: NvrConfig,
    base: Url,
}
#[cfg(feature = "native")]
impl DahuaClient {
    /// Target for platform reachability checks; never log or publish this value.
    pub fn network_host(&self) -> &str {
        self.base.host_str().unwrap_or("")
    }
    /// Fetch configured camera metadata without logging addresses or camera names.
    pub fn cameras(&self) -> Result<Vec<Camera>> {
        let response = self.get(CAMERA_LIST_PATH)?;
        let mut cameras = parse_camera_list(&read_bounded(response, MAX_PART as u64)?)?;
        if cameras.is_empty() {
            return Ok(cameras);
        }
        let titles = parse_channel_titles(&read_bounded(
            self.get(CHANNEL_TITLES_PATH)?,
            MAX_PART as u64,
        )?)?;
        for camera in &mut cameras {
            camera.name = titles
                .get(&camera.event_index()?)
                .filter(|name| !name.is_empty())
                .cloned()
                .ok_or(Error::Protocol)?;
        }
        Ok(cameras)
    }

    pub fn new(config: NvrConfig) -> Result<Self> {
        let base = base_url(&config.base_url)?;
        if config.connect_timeout_secs == 0
            || config.session_timeout_secs == 0
            || config.username.is_empty()
            || config.password.is_empty()
        {
            return Err(Error::Config);
        }
        let builder = Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
            .timeout(Duration::from_secs(config.session_timeout_secs))
            .tls_danger_accept_invalid_certs(config.tls_insecure);
        let stream_client = reqwest::Client::builder()
            .no_proxy()
            .redirect(Policy::none())
            .connect_timeout(Duration::from_secs(config.connect_timeout_secs))
            .read_timeout(Duration::from_secs(config.session_timeout_secs))
            .tls_danger_accept_invalid_certs(config.tls_insecure)
            .build()
            .map_err(|_| Error::Config)?;
        Ok(Self {
            client: builder.build().map_err(|_| Error::Config)?,
            stream_client,
            config,
            base,
        })
    }
    async fn open_event_stream(&self) -> Result<(reqwest::Response, String)> {
        let url = self.base.join(EVENTS_PATH).map_err(|_| Error::Config)?;
        let send = || self.stream_client.get(url.clone());
        let mut response = match self.config.auth {
            Auth::Basic => {
                send()
                    .basic_auth(&self.config.username, Some(&self.config.password))
                    .send()
                    .await
            }
            Auth::Digest => send().send().await,
        }
        .map_err(|_| Error::Transport)?;
        if response.status() == StatusCode::UNAUTHORIZED && matches!(self.config.auth, Auth::Digest)
        {
            let challenge = response
                .headers()
                .get_all(WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find(|v| v.starts_with("Digest "))
                .ok_or(Error::Authentication)?;
            let mut prompt = digest_auth::parse(challenge).map_err(|_| Error::Authentication)?;
            let uri = format!("{}?{}", url.path(), url.query().unwrap_or(""));
            let context =
                digest_auth::AuthContext::new(&self.config.username, &self.config.password, &uri);
            let header = prompt
                .respond(&context)
                .map_err(|_| Error::Authentication)?
                .to_string();
            response = send()
                .header("Authorization", header)
                .send()
                .await
                .map_err(|_| Error::Transport)?;
        }
        match response.status().as_u16() {
            200 => {}
            401 | 403 => return Err(Error::Authentication),
            code => return Err(Error::Http(code)),
        }
        let boundary = event_boundary(response.headers())?;
        Ok((response, boundary))
    }
    fn get(&self, path: &str) -> Result<Response> {
        let url = self.base.join(path).map_err(|_| Error::Config)?;
        if url.origin() != self.base.origin() {
            return Err(Error::Config);
        }
        let send = || self.client.get(url.clone());
        let mut response = match self.config.auth {
            Auth::Basic => send()
                .basic_auth(&self.config.username, Some(&self.config.password))
                .send(),
            Auth::Digest => send().send(),
        }
        .map_err(|_| Error::Transport)?;
        if response.status() == StatusCode::UNAUTHORIZED && matches!(self.config.auth, Auth::Digest)
        {
            let challenge = response
                .headers()
                .get_all(WWW_AUTHENTICATE)
                .iter()
                .filter_map(|v| v.to_str().ok())
                .find(|v| v.starts_with("Digest "))
                .ok_or(Error::Authentication)?;
            let mut prompt = digest_auth::parse(challenge).map_err(|_| Error::Authentication)?;
            let uri = match url.query() {
                Some(q) => format!("{}?{q}", url.path()),
                None => url.path().to_owned(),
            };
            let context =
                digest_auth::AuthContext::new(&self.config.username, &self.config.password, &uri);
            let header = prompt
                .respond(&context)
                .map_err(|_| Error::Authentication)?
                .to_string();
            response = send()
                .header("Authorization", header)
                .send()
                .map_err(|_| Error::Transport)?;
        }
        match response.status().as_u16() {
            200 => Ok(response),
            401 | 403 => Err(Error::Authentication),
            status => Err(Error::Http(status)),
        }
    }
    pub fn events(&self) -> Result<MultipartReader<Response>> {
        let response = self.get(EVENTS_PATH)?;
        let boundary = event_boundary(response.headers())?;
        MultipartReader::new(response, &boundary)
    }
    pub fn snapshot(&self, channel: u32) -> Result<Vec<u8>> {
        if channel == 0 {
            return Err(Error::Config);
        }
        let response = self.get(&format!("{SNAPSHOT_PATH}?channel={channel}"))?;
        let content_type = response
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if !content_type
            .split(';')
            .next()
            .unwrap_or("")
            .trim()
            .eq_ignore_ascii_case("image/jpeg")
        {
            return Err(Error::Snapshot);
        }
        if response
            .content_length()
            .is_some_and(|len| len > MAX_SNAPSHOT_BYTES)
        {
            return Err(Error::TooLarge);
        }
        let mut bytes = Vec::new();
        response
            .take(MAX_SNAPSHOT_BYTES + 1)
            .read_to_end(&mut bytes)
            .map_err(map_io)?;
        if bytes.len() as u64 > MAX_SNAPSHOT_BYTES {
            return Err(Error::TooLarge);
        }
        // Full decode belongs to the image layer; reject HTML/login pages here.
        if !bytes.starts_with(&[0xff, 0xd8, 0xff]) || !bytes.ends_with(&[0xff, 0xd9]) {
            return Err(Error::Snapshot);
        }
        Ok(bytes)
    }
}

#[derive(Default)]
struct CameraFields {
    unique_channel: Option<u32>,
    enabled: Option<bool>,
    device_enabled: Option<bool>,
    address: Option<String>,
}

pub fn parse_camera_list(bytes: &[u8]) -> Result<Vec<Camera>> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::Protocol)?;
    let mut records = std::collections::BTreeMap::<u32, CameraFields>::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (key, value) = line.split_once('=').ok_or(Error::Protocol)?;
        let Some(rest) = key.trim().strip_prefix("camera[") else {
            continue;
        };
        let (record, field) = rest.split_once(']').ok_or(Error::Protocol)?;
        let record: u32 = record.parse().map_err(|_| Error::Protocol)?;
        let fields = records.entry(record).or_default();
        let value = value.trim().trim_matches('"').to_owned();
        match field {
            ".UniqueChannel" => {
                if fields
                    .unique_channel
                    .replace(value.parse().map_err(|_| Error::Protocol)?)
                    .is_some()
                {
                    return Err(Error::Protocol);
                }
            }
            ".Enable" => {
                if fields.enabled.replace(parse_bool(&value)?).is_some() {
                    return Err(Error::Protocol);
                }
            }
            ".DeviceInfo.Enable" => {
                if fields.device_enabled.replace(parse_bool(&value)?).is_some() {
                    return Err(Error::Protocol);
                }
            }
            ".DeviceInfo.Address" => fields.address = Some(value),
            _ => {}
        }
    }
    if records.is_empty() {
        return Err(Error::Protocol);
    }
    let mut cameras = Vec::new();
    for fields in records.into_values() {
        if fields.enabled != Some(true) || fields.device_enabled != Some(true) {
            continue;
        }
        let channel = fields.unique_channel.ok_or(Error::Protocol)?;
        let index = channel.checked_add(1).ok_or(Error::Protocol)?;
        let Some(address) = fields.address.filter(|address| !address.is_empty()) else {
            continue;
        };
        cameras.push(Camera {
            index,
            name: String::new(),
            address,
            area_mask: vec![false; AREA_MASK_BITS],
        });
    }
    cameras.sort_by_key(|camera| camera.index);
    if cameras
        .windows(2)
        .any(|pair| pair[0].index == pair[1].index)
    {
        return Err(Error::Protocol);
    }
    Ok(cameras)
}

#[cfg(feature = "native")]
fn read_bounded(mut response: Response, max_size: u64) -> Result<Vec<u8>> {
    if response
        .content_length()
        .is_some_and(|length| length > max_size)
    {
        return Err(Error::TooLarge);
    }
    let mut bytes = Vec::new();
    response
        .by_ref()
        .take(max_size + 1)
        .read_to_end(&mut bytes)
        .map_err(map_io)?;
    if bytes.len() as u64 > max_size {
        return Err(Error::TooLarge);
    }
    Ok(bytes)
}

pub fn parse_channel_titles(bytes: &[u8]) -> Result<std::collections::BTreeMap<u32, String>> {
    let text = std::str::from_utf8(bytes).map_err(|_| Error::Protocol)?;
    let mut titles = std::collections::BTreeMap::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        let (key, title) = line.split_once('=').ok_or(Error::Protocol)?;
        let Some(index) = key
            .trim()
            .strip_prefix("table.ChannelTitle[")
            .and_then(|key| key.strip_suffix("].Name"))
        else {
            continue;
        };
        let index: u32 = index.parse().map_err(|_| Error::Protocol)?;
        if titles.insert(index, title.trim().to_owned()).is_some() {
            return Err(Error::Protocol);
        }
    }
    if titles.is_empty() {
        return Err(Error::Protocol);
    }
    Ok(titles)
}

/// Parse an RFC 7231 HTTP Date header into Unix milliseconds.
pub fn parse_http_date_ms(value: &str) -> Option<u64> {
    let (_, date) = value.split_once(',')?;
    let mut parts = date.split_ascii_whitespace();
    let day = parts.next()?.parse::<u32>().ok()?;
    let month = match parts.next()? {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year = parts.next()?.parse::<i64>().ok()?;
    let mut time = parts.next()?.split(':');
    let hour = time.next()?.parse::<u32>().ok()?;
    let minute = time.next()?.parse::<u32>().ok()?;
    let second = time.next()?.parse::<u32>().ok()?;
    if parts.next()? != "GMT"
        || day == 0
        || day > days_in_month(year, month)?
        || hour > 23
        || minute > 59
        || second > 59
    {
        return None;
    }
    let year = year.checked_sub(if month <= 2 { 1 } else { 0 })?;
    let era = year.div_euclid(400);
    let year_of_era = year - era * 400;
    let adjusted_month = i64::from(month) + if month > 2 { -3 } else { 9 };
    let day_of_year = (153 * adjusted_month + 2) / 5 + i64::from(day) - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    let days = era
        .checked_mul(146_097)?
        .checked_add(day_of_era)?
        .checked_sub(719_468)?;
    let seconds = days
        .checked_mul(86_400)?
        .checked_add(i64::from(hour) * 3_600 + i64::from(minute) * 60 + i64::from(second))?;
    u64::try_from(seconds).ok()?.checked_mul(1_000)
}

/// Parse Dahua `global.cgi?action=getCurrentTime` output. The API returns
/// `result = YYYY-M-D H:M:S` in the recorder's local timezone.
pub fn parse_current_time_response(body: &[u8]) -> Option<String> {
    let response = std::str::from_utf8(body).ok()?.trim();
    let (key, value) = response.split_once('=')?;
    let value = value.trim();
    (key.trim() == "result" && parse_local_datetime_components(value).is_some())
        .then(|| value.to_owned())
}

/// Parse and strictly validate a Dahua local timestamp before timezone conversion.
pub fn parse_local_datetime_components(value: &str) -> Option<(i32, u32, u32, u32, u32, u32)> {
    let (date, time) = value.split_once(' ')?;
    let mut date = date.split('-');
    let year = date.next()?.parse::<i32>().ok()?;
    let month = date.next()?.parse::<u32>().ok()?;
    let day = date.next()?.parse::<u32>().ok()?;
    if date.next().is_some() || !(1970..=9999).contains(&year) {
        return None;
    }
    let month_days = days_in_month(i64::from(year), month)?;
    if !(1..=month_days).contains(&day) {
        return None;
    }
    let mut time = time.split(':');
    let hour = time.next()?.parse::<u32>().ok()?;
    let minute = time.next()?.parse::<u32>().ok()?;
    let second = time.next()?.parse::<u32>().ok()?;
    if time.next().is_some() || hour > 23 || minute > 59 || second > 59 {
        return None;
    }
    Some((year, month, day, hour, minute, second))
}

/// Return the 90% history prune limit and card usage not owned by history.
pub fn history_storage_budget(
    total_bytes: u64,
    free_bytes: u64,
    tracked_history_bytes: u64,
) -> Option<(u64, u64)> {
    if total_bytes == 0 || free_bytes > total_bytes {
        return None;
    }
    let card_used_bytes = total_bytes - free_bytes;
    Some((
        total_bytes.saturating_mul(90) / 100,
        card_used_bytes.saturating_sub(tracked_history_bytes),
    ))
}

fn days_in_month(year: i64, month: u32) -> Option<u32> {
    Some(match month {
        1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
        4 | 6 | 9 | 11 => 30,
        2 if year % 4 == 0 && (year % 100 != 0 || year % 400 == 0) => 29,
        2 => 28,
        _ => return None,
    })
}

fn parse_bool(value: &str) -> Result<bool> {
    match value.to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        _ => Err(Error::Protocol),
    }
}

#[cfg(feature = "native")]
fn event_boundary(headers: &reqwest::header::HeaderMap) -> Result<String> {
    let content_type = headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .ok_or(Error::Protocol)?;
    parse_event_multipart_boundary(content_type)
}

#[cfg(test)]
mod camera_settings_tests {
    use super::{
        BoundedReadError, CameraSettings, Config, DEFAULT_DEV_STORAGE_BUDGET_MB, Error,
        MAX_CONFIG_BYTES, MAX_SNAPSHOT_BYTES, MessageDeadline, ScheduleSettings, ScheduledMode,
        basic_authorization_header_value, history_storage_budget, parse_current_time_response,
        parse_event_multipart_boundary, parse_http_date_ms, parse_local_datetime_components,
        read_limited_bytes, sidecar_path,
    };
    use std::{
        io::Cursor,
        time::{Duration, Instant},
    };

    #[test]
    fn message_deadline_expires_without_fresh_complete_messages() {
        let start = Instant::now();
        assert!(MessageDeadline::new(Duration::ZERO, start).is_none());
        let deadline = MessageDeadline::new(Duration::from_secs(15), start).unwrap();
        assert!(!deadline.is_expired(start + Duration::from_secs(14)));
        assert!(deadline.is_expired(start + Duration::from_secs(15)));

        let heartbeat = start + Duration::from_secs(10);
        deadline.refresh(heartbeat);
        assert!(!deadline.is_expired(heartbeat + Duration::from_secs(14)));
        assert!(deadline.is_expired(heartbeat + Duration::from_secs(15)));
    }

    #[test]
    fn bounded_reader_accepts_the_limit_and_rejects_oversized_bodies() {
        assert_eq!(MAX_SNAPSHOT_BYTES, 8 * 1024 * 1024);
        assert_eq!(
            read_limited_bytes(Cursor::new(b"1234"), 4),
            Ok(b"1234".to_vec())
        );
        assert_eq!(
            read_limited_bytes(Cursor::new(b"12345"), 4),
            Err(BoundedReadError::TooLarge)
        );
        assert_eq!(read_limited_bytes(Cursor::new(b""), 0), Ok(Vec::new()));
    }

    #[test]
    fn http_date_converts_to_unix_time_and_rejects_invalid_dates() {
        assert_eq!(
            parse_http_date_ms("Sun, 06 Nov 1994 08:49:37 GMT"),
            Some(784_111_777_000)
        );
        assert_eq!(parse_http_date_ms("Mon, 29 Feb 2023 12:00:00 GMT"), None);
        assert_eq!(parse_http_date_ms("Mon, 01 Jan 2024 25:00:00 GMT"), None);
        assert_eq!(parse_http_date_ms("not a date"), None);
    }

    #[test]
    fn dahua_current_time_response_accepts_local_time_and_rejects_invalid_payloads() {
        assert_eq!(
            parse_current_time_response(b"result = 2026-11-28 22:15:09\r\n"),
            Some("2026-11-28 22:15:09".to_owned())
        );
        assert_eq!(
            parse_current_time_response(b"result=2026-7-3 8:05:02"),
            Some("2026-7-3 8:05:02".to_owned())
        );
        assert_eq!(parse_current_time_response(b"result = ERROR"), None);
        assert_eq!(
            parse_current_time_response(b"time = 2026-11-28 22:15:09"),
            None
        );
    }

    #[test]
    fn schedule_handles_daytime_and_overnight_windows() {
        let mut schedule = ScheduleSettings {
            auto_arm_enabled: true,
            auto_arm_hour: 22,
            auto_arm_minute: 0,
            auto_disarm_enabled: true,
            auto_disarm_hour: 7,
            auto_disarm_minute: 30,
        };
        assert_eq!(
            schedule.mode_at_minute(21 * 60),
            Some(ScheduledMode::Disarmed)
        );
        assert_eq!(schedule.mode_at_minute(22 * 60), Some(ScheduledMode::Armed));
        assert_eq!(schedule.mode_at_minute(6 * 60), Some(ScheduledMode::Armed));
        assert_eq!(
            schedule.mode_at_minute(7 * 60 + 30),
            Some(ScheduledMode::Disarmed)
        );
        assert_eq!(
            schedule.transition_at_minute(22 * 60),
            Some(ScheduledMode::Armed)
        );
        assert_eq!(
            schedule.transition_at_minute(7 * 60 + 30),
            Some(ScheduledMode::Disarmed)
        );

        schedule.auto_arm_hour = 8;
        schedule.auto_disarm_hour = 18;
        schedule.auto_disarm_minute = 0;
        assert_eq!(
            schedule.mode_at_minute(7 * 60 + 59),
            Some(ScheduledMode::Disarmed)
        );
        assert_eq!(schedule.mode_at_minute(8 * 60), Some(ScheduledMode::Armed));
        assert_eq!(
            schedule.mode_at_minute(18 * 60),
            Some(ScheduledMode::Disarmed)
        );
        assert_eq!(schedule.mode_at_minute(1_440), None);
    }

    fn config_file_path(label: &str) -> std::path::PathBuf {
        std::env::temp_dir().join(format!(
            "pager-{label}-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ))
    }

    fn valid_config() -> Config {
        serde_json::from_str(
            r#"{
                "schema_version": 1,
                "nvr": {
                    "base_url": "https://example.invalid",
                    "username": "test-user",
                    "password": "test-password",
                    "auth": "digest",
                    "connect_timeout_secs": 5,
                    "session_timeout_secs": 30,
                    "tls_insecure": true
                },
                "schedule": {
                    "auto_arm_enabled": false,
                    "auto_arm_hour": 22,
                    "auto_arm_minute": 0,
                    "auto_disarm_enabled": false,
                    "auto_disarm_hour": 7,
                    "auto_disarm_minute": 0
                },
                "cameras": [],
                "dev": {"demo_mode": false, "storage_limit_mb": 64},
                "esp32": {"wifi": {"ssid": "ExampleWiFi", "password": "example-password"}}
            }"#,
        )
        .unwrap()
    }

    fn remove_config_files(path: &std::path::Path) {
        let _ = std::fs::remove_file(path);
        let _ = std::fs::remove_file(sidecar_path(path, "bak"));
        let _ = std::fs::remove_file(sidecar_path(path, &format!("{}.tmp", std::process::id())));
    }

    #[test]
    fn area_mask_round_trips_as_compact_hex() {
        let mut mask = vec![false; 32 * 20];
        for index in [0, 7, 8, 319, 639] {
            mask[index] = true;
        }
        let settings = CameraSettings::from_mask(&mask).unwrap();
        assert_eq!(settings.area_mask.len(), 80 * 2);
        assert_eq!(settings.decode_mask().unwrap(), mask);

        let value = serde_json::to_value(&settings).unwrap();
        assert_eq!(value.as_object().unwrap().len(), 2);
        assert!(value.get("index").is_none());
        assert!(value.get("address").is_none());
        assert_eq!(value["camera_id"], "");
        assert!(value.get("name").is_none());
    }

    #[test]
    fn old_camera_metadata_is_not_accepted_in_config_entries() {
        let value = serde_json::json!({
            "index": 4,
            "name": "Test camera",
            "address": "192.0.2.4",
            "area_mask": "0".repeat(160),
        });
        assert!(serde_json::from_value::<CameraSettings>(value).is_err());
    }

    #[test]
    fn malformed_compact_mask_is_rejected() {
        let value = serde_json::json!({ "area_mask": "abcd" });
        assert!(serde_json::from_value::<CameraSettings>(value).is_err());
    }

    #[test]
    fn config_save_preserves_schema_order_and_loads_back() {
        let path = config_file_path("full-config-save");
        remove_config_files(&path);
        let config = valid_config();

        Config::save(&path, &config).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        let loaded = Config::load(&path).unwrap();

        assert!(text.find("schema_version").unwrap() < text.find("\"nvr\"").unwrap());
        assert!(text.find("\"nvr\"").unwrap() < text.find("\"schedule\"").unwrap());
        assert!(text.find("\"schedule\"").unwrap() < text.find("\"cameras\"").unwrap());
        assert!(text.find("\"cameras\"").unwrap() < text.find("\"dev\"").unwrap());
        assert!(text.find("\"dev\"").unwrap() < text.find("\"esp32\"").unwrap());
        assert_eq!(loaded.esp32.wifi.as_ref().unwrap().ssid, "ExampleWiFi");
        assert!(!sidecar_path(&path, "bak").exists());
        remove_config_files(&path);
    }

    #[test]
    fn config_load_recovers_backup_after_interrupted_replacement() {
        let path = config_file_path("config-recovery");
        remove_config_files(&path);
        let backup = sidecar_path(&path, "bak");
        std::fs::write(&path, serde_json::to_vec(&valid_config()).unwrap()).unwrap();
        std::fs::rename(&path, &backup).unwrap();

        let loaded = Config::load(&path).unwrap();

        assert_eq!(loaded.esp32.wifi.as_ref().unwrap().ssid, "ExampleWiFi");
        assert!(path.exists());
        assert!(!backup.exists());
        remove_config_files(&path);
    }

    #[test]
    fn configuration_reads_and_writes_are_bounded_without_replacing_valid_data() {
        let path = config_file_path("bounded-config");
        remove_config_files(&path);
        let valid = valid_config();
        Config::save(&path, &valid).unwrap();
        let original = std::fs::read(&path).unwrap();

        let mut oversized = valid_config();
        oversized.cameras = vec![CameraSettings {
            camera_id: "x".repeat(MAX_CONFIG_BYTES as usize),
            area_mask: "0".repeat(160),
        }];
        assert!(Config::save(&path, &oversized).is_err());
        assert_eq!(std::fs::read(&path).unwrap(), original);
        assert!(Config::load(&path).is_ok());

        std::fs::write(&path, vec![b' '; MAX_CONFIG_BYTES as usize + 1]).unwrap();
        assert!(Config::load(&path).is_err());
        remove_config_files(&path);
    }

    #[test]
    fn failed_config_save_keeps_the_existing_file_intact() {
        let path = config_file_path("config-save-failure");
        remove_config_files(&path);
        let original = valid_config();
        std::fs::write(&path, serde_json::to_vec(&original).unwrap()).unwrap();
        let backup = sidecar_path(&path, "bak");
        std::fs::create_dir(&backup).unwrap();

        assert!(Config::save(&path, &valid_config()).is_err());
        assert!(Config::load(&path).is_ok());

        std::fs::remove_dir(backup).unwrap();
        remove_config_files(&path);
    }

    #[test]
    fn saving_settings_persists_camera_id_and_keeps_nvr_config() {
        let path = std::env::temp_dir().join(format!(
            "pager-camera-settings-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let source = format!(
            r#"{{"schema_version":1,"nvr":{{"base_url":"https://example.invalid","username":"test","password":"secret","auth":"digest","connect_timeout_secs":5,"session_timeout_secs":10,"tls_insecure":true}},"cameras":[{{"area_mask":"{}"}}],"dev":{{"demo_mode":true,"storage_limit_mb":64}},"esp32":{{"wifi":{{"ssid":"ExampleWiFi","password":"example-password"}}}}}}"#,
            "0".repeat(160)
        );
        std::fs::write(&path, source).unwrap();
        let settings = CameraSettings::identified("Furtka", &vec![true; 32 * 20]).unwrap();

        Config::save_camera_settings(&path, &[settings]).unwrap();

        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["nvr"]["base_url"], "https://example.invalid");
        assert_eq!(saved["dev"]["demo_mode"], true);
        assert_eq!(saved["dev"]["storage_limit_mb"], 64);
        assert_eq!(saved["esp32"]["wifi"]["ssid"], "ExampleWiFi");
        assert_eq!(saved["esp32"]["wifi"]["password"], "example-password");
        assert_eq!(saved["cameras"][0].as_object().unwrap().len(), 2);
        assert_eq!(saved["cameras"][0]["camera_id"], "Furtka");
        assert_eq!(
            saved["cameras"][0]["area_mask"].as_str().unwrap().len(),
            160
        );
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.find("schema_version").unwrap() < text.find("\"nvr\"").unwrap());
        assert!(text.find("\"nvr\"").unwrap() < text.find("\"schedule\"").unwrap());
        assert!(text.find("\"schedule\"").unwrap() < text.find("\"cameras\"").unwrap());
        assert!(text.find("\"cameras\"").unwrap() < text.find("\"dev\"").unwrap());
        assert!(text.find("\"dev\"").unwrap() < text.find("\"esp32\"").unwrap());
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn saving_schedule_preserves_esp32_wifi_settings() {
        let path = std::env::temp_dir().join(format!(
            "pager-schedule-settings-{}-{}.json",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let source = r#"{"schema_version":1,"nvr":{"base_url":"https://example.invalid","username":"test","password":"secret","auth":"digest","connect_timeout_secs":5,"session_timeout_secs":10,"tls_insecure":true},"cameras":[],"esp32":{"wifi":{"ssid":"ExampleWiFi","password":"example-password"}}}"#.to_owned();
        std::fs::write(&path, source).unwrap();

        Config::save_schedule(&path, &ScheduleSettings::default()).unwrap();

        let saved: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
        assert_eq!(saved["esp32"]["wifi"]["ssid"], "ExampleWiFi");
        assert_eq!(saved["esp32"]["wifi"]["password"], "example-password");
        let _ = std::fs::remove_file(path);
    }

    #[test]
    fn demo_mode_defaults_to_off_for_existing_config_files() {
        let value = serde_json::json!({
            "schema_version": 1,
            "nvr": {
                "base_url": "https://example.invalid",
                "username": "test",
                "password": "secret",
                "auth": "digest",
                "connect_timeout_secs": 5,
                "session_timeout_secs": 10,
                "tls_insecure": true
            },
            "cameras": []
        });
        let config: Config = serde_json::from_value(value).unwrap();
        assert!(!config.dev.demo_mode);
        assert_eq!(config.dev.storage_limit_mb, DEFAULT_DEV_STORAGE_BUDGET_MB);
    }

    #[test]
    fn basic_authorization_encodes_the_utf8_credentials_with_padding() {
        assert_eq!(
            basic_authorization_header_value("Aladdin", "open sesame"),
            "Basic QWxhZGRpbjpvcGVuIHNlc2FtZQ=="
        );
        assert_eq!(
            basic_authorization_header_value("user", ""),
            "Basic dXNlcjo="
        );
        assert_eq!(
            basic_authorization_header_value("usér", "páss"),
            "Basic dXPDqXI6cMOhc3M="
        );
    }

    #[test]
    fn event_multipart_boundary_is_extracted_and_validated() {
        assert_eq!(
            parse_event_multipart_boundary(
                "multipart/x-mixed-replace; charset=utf-8; boundary=--camera"
            )
            .unwrap(),
            "--camera"
        );
        assert_eq!(
            parse_event_multipart_boundary("Multipart/X-Mixed-Replace; boundary=\"myboundary\"")
                .unwrap(),
            "myboundary"
        );
        assert_eq!(
            parse_event_multipart_boundary("image/jpeg; boundary=x"),
            Err(Error::Protocol)
        );
        assert_eq!(
            parse_event_multipart_boundary("multipart/x-mixed-replace"),
            Err(Error::Protocol)
        );
        assert_eq!(
            parse_event_multipart_boundary(
                "multipart/x-mixed-replace; boundary=first; boundary=second"
            ),
            Err(Error::Protocol)
        );
        assert_eq!(
            parse_event_multipart_boundary("multipart/x-mixed-replace; boundary=bad\r\nvalue"),
            Err(Error::Protocol)
        );
    }

    #[test]
    fn local_event_timestamps_reject_impossible_dates_and_out_of_range_time() {
        assert_eq!(
            parse_local_datetime_components("2024-02-29 23:59:59"),
            Some((2024, 2, 29, 23, 59, 59))
        );
        assert_eq!(parse_local_datetime_components("2023-02-29 12:00:00"), None);
        assert_eq!(parse_local_datetime_components("2024-02-30 12:00:00"), None);
        assert_eq!(parse_local_datetime_components("2024-01-01 -1:00:00"), None);
        assert_eq!(parse_local_datetime_components("2024-01-01 24:00:00"), None);
        assert_eq!(
            parse_local_datetime_components("2024-01-01 12:00:00 extra"),
            None
        );
    }

    #[test]
    fn history_storage_budget_tracks_non_history_files_and_caps_at_ninety_percent() {
        assert_eq!(
            history_storage_budget(10_000, 2_000, 1_000),
            Some((9_000, 7_000))
        );
        assert_eq!(history_storage_budget(0, 0, 0), None);
        assert_eq!(history_storage_budget(10_000, 10_001, 0), None);
        assert_eq!(history_storage_budget(10_000, 0, 12_000), Some((9_000, 0)));
    }
}
