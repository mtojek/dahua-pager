# ESP32-S3 firmware

This is the ESP-IDF Rust firmware for the LOLIN S3. At startup, it briefly
tests the red and green status LEDs at 5% PWM brightness, then keeps red on
while ARMED and lights green during SD file reads and writes. The onboard RGB
LED on GPIO38 stays softly green while the firmware is running. It initializes
the ILI9488 480x320 LCD and renders the shared pager UI using a bounded row
buffer. The four action buttons and joystick navigate the UI. Touch taps open
Settings and camera rows, and a touch drag paints the area mask after its
snapshot loads. Touch wakes a sleeping display without activating the tap. After
60 seconds without user input, the display sleeps using the same backlight-off
behavior; a physical button or touch wakes it. Button sounds are currently
disabled.
The firmware opens the Dahua HTTPS event stream after Wi-Fi is online, handles
Basic and Digest authentication, parses the shared multipart protocol, and
retries failed streams with bounded backoff. The standby screen shows the same
NVR connection states as macOS. Opening Area Settings refreshes the enabled
camera list from the NVR, loads snapshots for editing, and saves masks to the
SD configuration. Human and vehicle Start events trigger alarms when their
rectangles intersect a saved mask; alarm JPEGs are also saved in History.
History images are loaded from SD only when selected. The history cap is 90% of
the card's FAT capacity. The MAX98357A alarm tone runs independently of the UI
and stops when the alarm is acknowledged; button sounds remain disabled.
Alarm JPEGs use Espressif's block decoder to send decoded rows to the LCD while
the remaining image is still being decoded. Unsupported JPEGs fall back to the
Rust decoder.

The local clock is initialized from the NVR's HTTP Date header or event
timestamps. Schedule transitions use Central European local time and wait until
one of those trusted time sources has synchronized the clock.
Copy [`../../config.example.json`](../../config.example.json) to the SD card
root as `config.esp32.json`. Fill in the NVR settings and
`esp32.wifi.ssid` / `esp32.wifi.password`; keep the completed file local and
never commit it. The firmware loads and validates the full configuration at
startup, then reads Wi-Fi credentials from its `esp32` section without logging
them. Saving the Schedule screen uses a temporary file and recoverable backup
so an interrupted write does not discard the last valid configuration.

This build currently requires `nvr.tls_insecure: true`, matching the local NVR's
curl `-k` setup. Certificate verification is disabled in ESP-IDF settings for
this firmware; do not use it on an untrusted network.

## Build

Install `espup`, then install the Xtensa toolchain and the build tools:

```sh
espup install
cargo install cargo-espflash
cargo install ldproxy
```

From this directory, load the environment created by `espup` and build:

```sh
. "$HOME/export-esp.sh"
cargo build
```

The project uses ESP-IDF `v6.1`. `esp-idf-sys` downloads and builds that version
on the first build. `ESP_IDF_TOOLS_INSTALL_DIR=global` keeps the ESP-IDF tools
in the standard global Espressif installation directory.

## Flash and monitor

Connect the ESP32-S3 over USB, then run from this directory:

```sh
cargo espflash flash --target xtensa-esp32s3-espidf --monitor
```

The serial monitor reports startup, connection-state changes, accepted smart
events, alarm and snapshot progress, input actions, and storage errors. The
uptime and free-heap summary is printed once a minute; routine NVR heartbeats,
ordinary motion events, raw joystick samples, and touch releases are omitted.
The LCD wiring matches the known-working Arduino project: CS GPIO3, DC GPIO10,
reset GPIO9, backlight GPIO14, MOSI GPIO11, and SCK GPIO12. The touch panel
uses CS GPIO8, IRQ GPIO18, and MISO GPIO13 on the same SPI bus, with the bus
configured at 1 MHz for touch and 40 MHz for LCD. At startup, the SD card on
GPIO39–42 is mounted without formatting and remains mounted for runtime; a
uniquely named temporary file is written, verified, and deleted. The custom
partition table reserves a 4 MiB factory app slot for the 16 MiB flash variant.
NVS remains at its existing offset; history and config stay on microSD.
