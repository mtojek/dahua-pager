# Implementation plan

Build the Dahua pager on macOS first, then port its shared Rust UI and alarm
logic to the ESP32-S3 handheld. The LCD is 480 × 320; hardware details come
from the [crd-esp32 project](https://github.com/mtojek/crd-esp32).

## Implemented

- Dahua event subscription with reconnects, live connection status and native
  macOS audio.
- Camera discovery from the NVR when entering Area Settings. Per-camera 32 × 20
  masks are saved in the local JSON config.
- `SmartMotionHuman` Start filtering by intersection with the saved camera
  mask. Motion events without a human rectangle do not create alarms.
- Alarm view with an NVR snapshot and detection rectangle. Snapshot capture is
  asynchronous and is not guaranteed to show the exact detection frame.
- ARMED, MUTED and DISARMED modes. ACK confirms alarms received so far; a new
  alarm wakes the display.
- Local event history with JPEG snapshots, browsing controls and a four-event
  text list on Standby. History keeps up to 1,000 records.
- macOS device preview with the 480 × 320 LCD and physical controls.
- The Mac device preview shows two status LEDs between the red button and LCD:
  red is on while ARMED; green indicates local file reads and writes. The
  ESP32 firmware drives the physical LEDs and holds green on during SD activity.
- ESP32-S3 firmware renders the shared 480 × 320 UI and handles the physical
  buttons, joystick, touch input, LCD sleep and wake.
- ESP32 Wi-Fi configuration is read from the local SD config. The Dahua HTTPS
  event transport, Digest authentication, multipart parsing, bounded event
  queue, heartbeat timeout and reconnect backoff are implemented.
- Human detections are checked against saved camera masks. Alarm snapshots are
  fetched asynchronously, stored with event history, and decoded at reduced
  size for the LCD.
- ESP32 history uses actual FAT capacity and keeps usage below 90%, pruning old
  snapshot records when needed. Config and history writes recover from
  interrupted replacement.
- ESP32 alarm audio runs independently over I2S; schedule transitions use
  Central European local time after SNTP or NVR time establishes a trusted
  clock.

Run the Mac app with `cargo run -p pager-macos`. It reads private
`config.local.json`; see [README.md](README.md).

## Remaining work

1. **Target build:** build the current `pager-esp32` code with the ESP-IDF
   toolchain. Host tests, Clippy and formatting do not compile the standalone
   ESP-IDF application.
2. **Hardware end-to-end check:** verify NVR disconnect/reconnect, a real
   in-area human alarm, snapshot/history save and browsing, ACK/audio behavior,
   schedule transitions, and recovery after a power cycle on the LOLIN S3.
3. **SD capacity edge case:** verify pruning and metadata retention on a nearly
   full card, then confirm configuration and existing history remain intact.

The Mac application and shared-crate test suites are host-verified. ESP32
runtime behavior is not considered complete until the target build and device
checks above pass. See [docs/esp32-port-plan.md](docs/esp32-port-plan.md) for
the detailed sequence.

## Accepted behavior

- Only accepted human detections inside a camera's saved mask create alarms.
- ARMED sounds new alarms; MUTED records them silently; DISARMED ignores new
  detections. The repeating alarm lasts at most five minutes per episode.
- ACK confirms all alarms received before the action and stops current sound.
  It does not change the mode or clear history.
- Alarm and History snapshots come from the NVR after detection; they may show
  a later frame. The original NVR image caption is preserved.
- The red status LED stays on in ARMED and is off in MUTED and DISARMED. The
  green status LED stays on during file reads and writes.
- The Mac history store uses up to 90% of its configurable development budget,
  pruning oldest complete records and snapshots first. If no complete record
  can be pruned, new snapshots are rejected; event metadata is kept when it fits.
- Keep local NVR credentials, camera names and captures out of Git and logs.
