# Implementation plan

The macOS app and the LOLIN S3 (ESP32-S3) pager are implemented. This file
tracks remaining device validation and the agreed product behavior.

## Implemented

- Dahua event subscription with reconnects, live connection status and native
  macOS audio.
- Camera discovery from the NVR when entering Area Settings. Per-camera 32 × 20
  masks are saved in the local JSON config.
- On macOS, `SmartMotionHuman` Start events are filtered by intersection with
  the saved camera mask. On ESP32, `SmartMotionHuman` and
  `SmartMotionVehicle` Start events use the same filtering.
- Motion events without an object rectangle do not create alarms.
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
  Its onboard RGB LED stays softly green while the firmware is running.
- ESP32-S3 firmware renders the shared 480 × 320 UI and handles the physical
  buttons, joystick, touch input, LCD sleep and wake.
- ESP32 Wi-Fi configuration is read from the local SD config. The Dahua HTTPS
  event transport, Digest authentication, multipart parsing, bounded event
  queue, heartbeat timeout and reconnect backoff are implemented.
- Human and vehicle detections are checked against saved camera masks. Alarm
  snapshots are fetched asynchronously, stored with event history, and decoded
  for progressive LCD rendering.
- ESP32 history uses actual FAT capacity and keeps usage below 90%, pruning old
  snapshot records when needed. Config and history writes recover from
  interrupted replacement.
- ESP32 alarm audio runs independently over I2S. The clock is initialized from
  the NVR's HTTP Date response or event timestamps; SNTP is not used.

Run the Mac app with `cargo run -p pager-macos`. It reads private
`config.local.json`; see [README.md](README.md).

## Remaining work

1. **Hardware end-to-end check:** verify NVR disconnect/reconnect, a real
   in-area human alarm, snapshot/history save and browsing, ACK/audio behavior,
   schedule transitions, and recovery after a power cycle on the LOLIN S3.
2. **SD capacity edge case:** verify pruning and metadata retention on a nearly
   full card, then confirm configuration and existing history remain intact.

The firmware has been built and exercised on hardware. These remaining checks
are additional reliability validation, not unimplemented port tasks.

## Accepted behavior

- Only accepted human or vehicle detections inside a camera's saved mask create
  alarms.
- ARMED sounds and displays new alarms; MUTED records detections in history
  without sound or an alarm screen; DISARMED ignores new detections. The
  repeating alarm lasts at most five minutes per episode.
- ACK confirms all alarms received before the action and stops current sound.
  It does not change the mode or clear history.
- After 60 seconds without user activity, the ESP32 display sleeps using the
  manual Sleep behavior. Buttons or touch wake it without triggering the
  button's normal action.
- Alarm and History snapshots come from the NVR after detection; they may show
  a later frame. The original NVR image caption is preserved.
- The red status LED stays on in ARMED and is off in MUTED and DISARMED. The
  green status LED stays on during file reads and writes.
- The Mac history store uses up to 90% of its configurable development budget,
  pruning oldest complete records and snapshots first. If no complete record
  can be pruned, new snapshots are rejected; event metadata is kept when it fits.
- Keep local NVR credentials, camera names and captures out of Git and logs.
