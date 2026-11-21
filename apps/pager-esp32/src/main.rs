mod inputs;
mod lcd;
mod leds;
mod storage;
mod wifi;

use embedded_graphics::{pixelcolor::Rgb565, prelude::RgbColor};
use pager_core::Pager;
use pager_ui::{classify_joystick, ConnectionStatus, JoystickRepeater, Ui, RENDER_TILE_PIXELS};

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

    let peripherals = match esp_idf_svc::hal::peripherals::Peripherals::take() {
        Ok(peripherals) => peripherals,
        Err(error) => {
            log::error!("[INIT] failed to acquire hardware peripherals: {error}");
            return;
        }
    };
    let mut status_leds =
        match leds::StatusLeds::new(peripherals.pins.gpio1, peripherals.pins.gpio2) {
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
    let mut buttons = match inputs::create_buttons(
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
    log::info!("[INPUT] buttons use 30 ms debounce; joystick axes use 12-bit ADC1 reads");

    let _storage = match storage::run_sd_self_test(
        peripherals.spi3,
        peripherals.pins.gpio39,
        peripherals.pins.gpio41,
        peripherals.pins.gpio40,
        peripherals.pins.gpio42,
    ) {
        Ok(storage) => Some(storage),
        Err(error) => {
            log::error!("[STORAGE] microSD self-test failed: {error}");
            None
        }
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
    ui.set_cameras(Vec::new());
    let mut pager = Pager::default();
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
    if let Err(error) = display.render_ui(
        &ui,
        &pager,
        ConnectionStatus::NoConfig,
        "--:--",
        &mut tile_buffer,
        &mut transfer_buffer,
    ) {
        log::error!("[LCD] shared pager UI render failed: {error}");
        return;
    }

    log::info!("[APP] startup complete; shared pager standby displayed");

    let mut wifi = match wifi::WifiConnection::start(peripherals.modem) {
        Ok(wifi) => Some(wifi),
        Err(error) => {
            log::warn!("[WIFI] connection unavailable: {error}");
            None
        }
    };

    let started_at = std::time::Instant::now();
    let mut last_heartbeat = started_at;
    let mut last_axis_log = started_at;
    let mut last_axis_read = started_at;
    let mut joystick_repeater = JoystickRepeater::default();
    let mut last_x = match joystick_x.read_raw() {
        Ok(value) => value,
        Err(error) => {
            log::error!("[JOYSTICK] initial X read failed: {error}");
            return;
        }
    };
    let mut last_y = match joystick_y.read_raw() {
        Ok(value) => value,
        Err(error) => {
            log::error!("[JOYSTICK] initial Y read failed: {error}");
            return;
        }
    };
    let joystick_center = (last_x, last_y);
    log::info!("[JOYSTICK] initial raw ADC values x={last_x} y={last_y}; move stick to test");

    loop {
        if let Some(wifi) = &mut wifi {
            wifi.poll();
        }

        let mut redraw = false;
        for (button_index, button) in buttons.iter_mut().enumerate() {
            if button.poll() {
                if button_index == 0 {
                    let was_asleep = ui.is_asleep();
                    if ui.press_joystick() {
                        log::info!(
                            "[INPUT] joystick press={}; screen={:?}",
                            if was_asleep {
                                "wake"
                            } else {
                                "toggle area cell"
                            },
                            ui.screen
                        );
                        redraw = true;
                    }
                } else {
                    let physical_index = button_index - 1;
                    if let Some(action) = ui.press_action_button(physical_index, &mut pager) {
                        log::info!(
                            "[INPUT] BTN{} action={action:?}; screen={:?}",
                            physical_index + 1,
                            ui.screen
                        );
                        redraw = true;
                    } else {
                        log::info!(
                            "[INPUT] BTN{} has no action on screen={:?}",
                            physical_index + 1,
                            ui.screen
                        );
                    }
                }
            }
        }

        if let Err(error) = display.poll_touch() {
            log::error!("[TOUCH] read failed: {error}");
            return;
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
            if let Some(direction) = joystick_repeater.poll(direction, now_ms) {
                if ui.joystick_move(direction, &mut pager) {
                    log::info!(
                        "[INPUT] joystick direction={direction:?}; screen={:?}",
                        ui.screen
                    );
                    redraw = true;
                }
            }

            if last_axis_log.elapsed() >= std::time::Duration::from_millis(100) {
                if current_x.abs_diff(last_x) >= 80 || current_y.abs_diff(last_y) >= 80 {
                    log::info!("[JOYSTICK] raw ADC x={current_x} y={current_y}");
                    last_x = current_x;
                    last_y = current_y;
                }
                last_axis_log = std::time::Instant::now();
            }
            last_axis_read = std::time::Instant::now();
        }

        if redraw {
            if let Err(error) = display.render_ui(
                &ui,
                &pager,
                ConnectionStatus::NoConfig,
                "--:--",
                &mut tile_buffer,
                &mut transfer_buffer,
            ) {
                log::error!("[LCD] redraw failed: {error}");
                return;
            }
        }

        if last_heartbeat.elapsed() >= std::time::Duration::from_secs(10) {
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
