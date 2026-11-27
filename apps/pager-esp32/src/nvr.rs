//! Native ESP-IDF HTTP transport for the Dahua event subscription.

use digest_auth::{parse as parse_digest_challenge, AuthContext};
use esp_idf_svc::{
    hal::io::Read as EmbeddedRead,
    handle::RawHandle,
    http::{
        client::{Configuration, EspHttpConnection},
        Method,
    },
};
use pager_dahua::{
    basic_authorization_header_value, parse_camera_list, parse_channel_titles,
    parse_current_time_response, parse_event_multipart_boundary, parse_http_date_ms, Auth, Camera,
    Message, MessageDeadline, MultipartReader, NvrConfig, MAX_SNAPSHOT_BYTES,
};
use pager_ui::ConnectionStatus;
use std::{
    io::{self, Read},
    sync::mpsc::{self, Receiver, SyncSender},
    thread,
    time::{Duration, Instant},
};

const EVENTS_PATH: &str = "/cgi-bin/eventManager.cgi?action=attach&codes=%5BAll%5D&heartbeat=5";
const CURRENT_TIME_PATH: &str = "/cgi-bin/global.cgi?action=getCurrentTime";
const CAMERA_LIST_PATH: &str = "/cgi-bin/LogicDeviceManager.cgi?action=getCameraAll";
const CHANNEL_TITLES_PATH: &str = "/cgi-bin/configManager.cgi?action=getConfig&name=ChannelTitle";
const SNAPSHOT_PATH: &str = "/cgi-bin/snapshot.cgi?channel=";
const QUEUE_CAPACITY: usize = 32;
const MAX_API_RESPONSE: u64 = 256 * 1024;
const MAX_HTTP_TIMEOUT_SECS: u64 = 120;

pub enum NvrUpdate {
    Status(ConnectionStatus),
    Time(u64),
    LocalTime(String),
    Dropped(u64),
    Message(Message),
}

pub struct NvrMonitor {
    updates: Receiver<NvrUpdate>,
}

impl NvrMonitor {
    pub fn start(config: NvrConfig) -> Result<Self, String> {
        let (sender, updates) = mpsc::sync_channel(QUEUE_CAPACITY);
        let time_config = config.clone();
        let time_sender = sender.clone();
        thread::Builder::new()
            .name("dahua-events".to_owned())
            // HTTPS/TLS handshake plus multipart parsing need more than the
            // default pthread stack, especially with Digest authentication.
            .stack_size(16 * 1024)
            .spawn(move || event_worker(config, sender))
            .map_err(|_| "NVR event worker could not start".to_owned())?;
        if thread::Builder::new()
            .name("dahua-clock".to_owned())
            .stack_size(16 * 1024)
            .spawn(move || match fetch_current_time(&time_config) {
                Ok(local_time) => {
                    log::info!("[TIME] NVR current-time API response received");
                    let _ = time_sender.send(NvrUpdate::LocalTime(local_time));
                }
                Err(error) => log::warn!("[TIME] NVR current-time API request failed: {error}"),
            })
            .is_err()
        {
            log::warn!("[TIME] NVR current-time worker could not start");
        }
        Ok(Self { updates })
    }

    pub fn try_recv(&self) -> Option<NvrUpdate> {
        self.updates.try_recv().ok()
    }
}

fn event_worker(config: NvrConfig, sender: SyncSender<NvrUpdate>) {
    let mut retry_secs = 2_u64;
    let mut dropped_messages = 0_u64;
    loop {
        if sender
            .send(NvrUpdate::Status(ConnectionStatus::Connecting))
            .is_err()
        {
            return;
        }
        match open_event_stream(&config) {
            Ok((mut stream, boundary, server_time)) => {
                log::info!("[NVR] event stream established; event payloads are not logged");
                if sender
                    .send(NvrUpdate::Status(ConnectionStatus::Online))
                    .is_err()
                {
                    return;
                }
                if let Some(timestamp_ms) = server_time {
                    if sender.send(NvrUpdate::Time(timestamp_ms)).is_err() {
                        return;
                    }
                }
                let liveness_timeout = Duration::from_secs(config.session_timeout_secs.min(15));
                let Some(deadline) = MessageDeadline::new(liveness_timeout, Instant::now()) else {
                    log::error!("[NVR] invalid zero-length message liveness timeout");
                    return;
                };
                let mut messages = match MultipartReader::new(
                    HttpReader {
                        connection: &mut stream,
                        deadline: Some(&deadline),
                    },
                    &boundary,
                ) {
                    Ok(messages) => messages,
                    Err(_) => {
                        retry_wait(&sender, &mut retry_secs);
                        continue;
                    }
                };
                loop {
                    match messages.next_message() {
                        Ok(Some(message)) => {
                            deadline.refresh(Instant::now());
                            retry_secs = 2;
                            if sender.try_send(NvrUpdate::Message(message)).is_err() {
                                dropped_messages = dropped_messages.saturating_add(1);
                                log::warn!("[NVR] event queue full; dropping one incoming message");
                                if sender.send(NvrUpdate::Dropped(dropped_messages)).is_err() {
                                    return;
                                }
                            }
                        }
                        Ok(None) => {
                            log::warn!("[NVR] event stream ended");
                            break;
                        }
                        Err(error) => {
                            log::warn!("[NVR] event stream read failed: {error}");
                            break;
                        }
                    }
                }
            }
            Err(error) => log::warn!("[NVR] event subscription failed: {error}"),
        }
        retry_wait(&sender, &mut retry_secs);
    }
}

fn retry_wait(sender: &SyncSender<NvrUpdate>, retry_secs: &mut u64) {
    if sender
        .send(NvrUpdate::Status(ConnectionStatus::RetryWaiting))
        .is_err()
    {
        return;
    }
    log::info!("[NVR] retrying event subscription in {}s", *retry_secs);
    thread::sleep(Duration::from_secs(*retry_secs));
    *retry_secs = (*retry_secs * 2).min(30);
}

fn open_event_stream(
    config: &NvrConfig,
) -> Result<(EspHttpConnection, String, Option<u64>), String> {
    // Dahua sends a heartbeat every five seconds. Match the Mac client's
    // three-heartbeat watchdog even when the general session timeout is longer.
    let timeout_secs = config.session_timeout_secs.min(15);
    let connection = open_get(config, EVENTS_PATH, timeout_secs)?;
    if connection.status() != 200 {
        return Err(http_error(connection.status()));
    }
    let content_type = connection
        .header("Content-Type")
        .ok_or_else(|| "NVR response has no Content-Type".to_owned())?;
    let boundary = parse_event_multipart_boundary(content_type)
        .map_err(|_| "NVR response has an invalid multipart boundary".to_owned())?;
    let server_time = connection.header("Date").and_then(parse_http_date_ms);
    Ok((connection, boundary, server_time))
}

pub fn fetch_cameras(config: &NvrConfig) -> Result<Vec<Camera>, String> {
    let bytes = read_api_response(config, CAMERA_LIST_PATH)?;
    let mut cameras =
        parse_camera_list(&bytes).map_err(|_| "NVR camera list response is invalid".to_owned())?;
    if cameras.is_empty() {
        return Ok(cameras);
    }
    let bytes = read_api_response(config, CHANNEL_TITLES_PATH)?;
    let titles = parse_channel_titles(&bytes)
        .map_err(|_| "NVR camera title response is invalid".to_owned())?;
    for camera in &mut cameras {
        let index = camera
            .event_index()
            .map_err(|_| "NVR camera channel is invalid".to_owned())?;
        camera.name = titles
            .get(&index)
            .filter(|name| !name.is_empty())
            .cloned()
            .ok_or_else(|| "NVR camera title is missing".to_owned())?;
    }
    Ok(cameras)
}

pub fn fetch_snapshot(config: &NvrConfig, channel: u32) -> Result<Vec<u8>, String> {
    if channel == 0 {
        return Err("invalid NVR snapshot channel".to_owned());
    }
    let path = format!("{SNAPSHOT_PATH}{channel}");
    let mut connection = open_get(config, &path, config.connect_timeout_secs)?;
    if connection.status() != 200 {
        return Err(http_error(connection.status()));
    }
    let content_type = connection.header("Content-Type").unwrap_or("");
    if !content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .eq_ignore_ascii_case("image/jpeg")
    {
        return Err("NVR snapshot response is not JPEG".to_owned());
    }
    set_body_read_timeout(&connection, config.session_timeout_secs)?;
    let jpeg = read_limited(&mut connection, MAX_SNAPSHOT_BYTES, "NVR snapshot")?;
    if !jpeg.starts_with(&[0xff, 0xd8, 0xff]) || !jpeg.ends_with(&[0xff, 0xd9]) {
        return Err("NVR snapshot is an incomplete JPEG".to_owned());
    }
    Ok(jpeg)
}

fn read_api_response(config: &NvrConfig, path: &str) -> Result<Vec<u8>, String> {
    let mut connection = open_get(config, path, config.connect_timeout_secs)?;
    if connection.status() != 200 {
        return Err(http_error(connection.status()));
    }
    set_body_read_timeout(&connection, config.session_timeout_secs)?;
    read_limited(&mut connection, MAX_API_RESPONSE, "NVR API response")
}

fn fetch_current_time(config: &NvrConfig) -> Result<String, String> {
    let body = read_api_response(config, CURRENT_TIME_PATH)?;
    parse_current_time_response(&body)
        .ok_or_else(|| "NVR current-time API returned an invalid response".to_owned())
}

fn set_body_read_timeout(connection: &EspHttpConnection, timeout_secs: u64) -> Result<(), String> {
    let timeout = timeout_secs.clamp(1, MAX_HTTP_TIMEOUT_SECS);
    let timeout_ms = (timeout * 1000) as i32;
    let result = unsafe {
        esp_idf_svc::sys::esp_http_client_set_timeout_ms(connection.handle(), timeout_ms)
    };
    if result == esp_idf_svc::sys::ESP_OK {
        Ok(())
    } else {
        Err(format!("could not set NVR response read timeout: {result}"))
    }
}

fn open_get(
    config: &NvrConfig,
    path: &str,
    timeout_secs: u64,
) -> Result<EspHttpConnection, String> {
    let url = format!("{}{}", config.base_url.trim_end_matches('/'), path);
    let mut connection = new_http_connection(timeout_secs)?;

    request(&mut connection, &url, &[], "initial")?;
    if connection.status() == 401 {
        let authorization = match config.auth {
            Auth::Basic => basic_authorization_header_value(&config.username, &config.password),
            Auth::Digest => {
                let challenge = connection
                    .header("WWW-Authenticate")
                    .ok_or_else(|| "NVR did not provide an authentication challenge".to_owned())?;
                let mut prompt = parse_digest_challenge(challenge)
                    .map_err(|_| "NVR authentication challenge is unsupported".to_owned())?;
                let uri = url_path(&url);
                prompt
                    .respond(&AuthContext::new(&config.username, &config.password, uri))
                    .map_err(|_| "could not create NVR authentication response".to_owned())?
                    .to_string()
            }
        };

        // The NVR may close the unauthenticated keep-alive connection after
        // its 401 challenge. Retry on a fresh client instead of reusing that
        // socket for the authenticated request.
        drop(connection);
        let mut authenticated = new_http_connection(timeout_secs)?;
        request(
            &mut authenticated,
            &url,
            &[("Authorization", &authorization)],
            "authenticated",
        )?;
        if authenticated.status() == 401 || authenticated.status() == 403 {
            return Err("NVR authentication rejected".to_owned());
        }
        return Ok(authenticated);
    }

    if connection.status() == 403 {
        return Err("NVR authentication rejected".to_owned());
    }
    Ok(connection)
}

fn new_http_connection(timeout_secs: u64) -> Result<EspHttpConnection, String> {
    let timeout = Duration::from_secs(timeout_secs.clamp(1, MAX_HTTP_TIMEOUT_SECS));
    EspHttpConnection::new(&Configuration {
        timeout: Some(timeout),
        buffer_size: Some(4096),
        buffer_size_tx: Some(1024),
        ..Default::default()
    })
    .map_err(|error| format!("HTTP client initialization failed: {error:?}"))
}

fn http_error(status: u16) -> String {
    if status == 401 || status == 403 {
        "NVR authentication rejected".to_owned()
    } else {
        format!("NVR returned HTTP {status}")
    }
}

fn read_limited(
    connection: &mut EspHttpConnection,
    limit: u64,
    description: &str,
) -> Result<Vec<u8>, String> {
    pager_dahua::read_limited_bytes(
        HttpReader {
            connection,
            deadline: None,
        }
        .take(limit.saturating_add(1)),
        limit,
    )
    .map_err(|error| match error {
        pager_dahua::BoundedReadError::Read => format!("{description} download failed"),
        pager_dahua::BoundedReadError::TooLarge => {
            format!("{description} exceeds the {limit} byte device limit")
        }
        pager_dahua::BoundedReadError::InsufficientMemory => {
            format!("insufficient free PSRAM for {description}")
        }
    })
}

fn request(
    connection: &mut EspHttpConnection,
    url: &str,
    headers: &[(&str, &str)],
    phase: &str,
) -> Result<(), String> {
    connection
        .initiate_request(Method::Get, url, headers)
        .map_err(|error| format!("NVR {phase} HTTP request could not be opened: {error:?}"))?;
    connection
        .initiate_response()
        .map_err(|error| format!("NVR {phase} HTTP response could not be read: {error:?}"))
}

fn url_path(url: &str) -> &str {
    let authority_start = url.find("://").map_or(0, |index| index + 3);
    url[authority_start..]
        .find('/')
        .map_or("/", |index| &url[authority_start + index..])
}

struct HttpReader<'a> {
    connection: &'a mut EspHttpConnection,
    deadline: Option<&'a MessageDeadline>,
}

impl Read for HttpReader<'_> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if self
            .deadline
            .is_some_and(|deadline| deadline.is_expired(Instant::now()))
        {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "NVR stream delivered no complete message before its liveness deadline",
            ));
        }
        EmbeddedRead::read(self.connection, buffer)
            .map_err(|error| io::Error::other(error.to_string()))
    }
}
