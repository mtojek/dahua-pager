//! Status LEDs on the LOLIN S3 (red GPIO1, green GPIO2).

use esp_idf_svc::hal::{
    delay::FreeRtos,
    gpio::OutputPin,
    ledc::{config::TimerConfig, LedcChannel, LedcDriver, LedcTimer, LedcTimerDriver, LowSpeed},
    rmt::{
        config::{MemoryAccess, TransmitConfig, TxChannelConfig},
        encoder::simple_encoder::{EncoderCallback, NotEnoughSpace, SimpleEncoder, SymbolBuffer},
        PinState, Symbol, TxChannelDriver,
    },
    units::{FromValueType, Hertz},
};
use esp_idf_svc::sys::EspError;
use std::time::Duration;

const LED_BRIGHTNESS_PERCENT: u32 = 5;
const SYSTEM_LED_RESOLUTION: Hertz = Hertz(10_000_000);
const SYSTEM_LED_COLOR_GRB: [u8; 3] = [6, 0, 0];

pub struct StatusLeds<'d> {
    red: LedcDriver<'d>,
    green: LedcDriver<'d>,
    // Keep the timer alive for both PWM channels; place it last so it drops last.
    _timer: LedcTimerDriver<'d, esp_idf_svc::hal::ledc::LowSpeed>,
    red_on: bool,
    green_on: bool,
}

/// The LOLIN S3's built-in addressable RGB LED, held at a dim green while the
/// firmware is running. It is separate from the two external status LEDs.
pub struct SystemLed<'d> {
    _channel: TxChannelDriver<'d>,
}

impl<'d> SystemLed<'d> {
    pub fn new(pin: impl OutputPin + 'd) -> Result<Self, EspError> {
        let config = TxChannelConfig {
            resolution: SYSTEM_LED_RESOLUTION,
            memory_access: MemoryAccess::Indirect {
                memory_block_symbols: 64,
            },
            transaction_queue_depth: 1,
            ..Default::default()
        };
        let mut channel = TxChannelDriver::new(pin, &config)?;
        let mut symbols = Vec::with_capacity(25);

        for byte in SYSTEM_LED_COLOR_GRB {
            for bit in (0..8).rev() {
                let one = byte & (1 << bit) != 0;
                symbols.push(if one {
                    Symbol::new_with(
                        SYSTEM_LED_RESOLUTION,
                        PinState::High,
                        Duration::from_nanos(700),
                        PinState::Low,
                        Duration::from_nanos(600),
                    )?
                } else {
                    Symbol::new_with(
                        SYSTEM_LED_RESOLUTION,
                        PinState::High,
                        Duration::from_nanos(350),
                        PinState::Low,
                        Duration::from_nanos(800),
                    )?
                });
            }
        }
        symbols.push(Symbol::new_half_split(
            SYSTEM_LED_RESOLUTION,
            PinState::Low,
            PinState::Low,
            Duration::from_micros(80),
        )?);

        let encoder = SimpleEncoder::with_config(IdentityEncoder, &Default::default())?;
        channel.send_and_wait(encoder, &symbols, &TransmitConfig::default())?;
        FreeRtos::delay_ms(1);
        log::info!("[LED] built-in RGB LED is on at dim green; data GPIO38");
        Ok(Self { _channel: channel })
    }
}

struct IdentityEncoder;

impl EncoderCallback for IdentityEncoder {
    type Item = Symbol;

    fn encode(
        &mut self,
        input: &[Symbol],
        output: &mut SymbolBuffer<'_>,
    ) -> Result<(), NotEnoughSpace> {
        output.write_all(input)
    }
}

impl<'d> StatusLeds<'d> {
    pub fn new<T, C1, C2>(
        timer_peripheral: T,
        red_channel: C1,
        green_channel: C2,
        red_pin: impl OutputPin + 'd,
        green_pin: impl OutputPin + 'd,
    ) -> Result<Self, EspError>
    where
        T: LedcTimer<SpeedMode = LowSpeed> + 'd,
        C1: LedcChannel<SpeedMode = LowSpeed> + 'd,
        C2: LedcChannel<SpeedMode = LowSpeed> + 'd,
    {
        let timer = LedcTimerDriver::new(
            timer_peripheral,
            &TimerConfig::default().frequency(5_u32.kHz().into()),
        )?;
        let mut red = LedcDriver::new(red_channel, &timer, red_pin)?;
        let mut green = LedcDriver::new(green_channel, &timer, green_pin)?;
        red.set_duty(0)?;
        green.set_duty(0)?;
        log::info!(
            "[LED] PWM configured frequency=5000Hz brightness={}%; on-duty={}/{}",
            LED_BRIGHTNESS_PERCENT,
            red.get_max_duty() * LED_BRIGHTNESS_PERCENT / 100,
            red.get_max_duty()
        );
        Ok(Self {
            red,
            green,
            _timer: timer,
            red_on: false,
            green_on: false,
        })
    }

    /// Briefly lights each LED separately, matching the working Arduino check.
    pub fn startup_test(&mut self) -> Result<(), EspError> {
        log::info!(
            "[LED] testing PWM status LEDs at {}% brightness: red GPIO1, then green GPIO2",
            LED_BRIGHTNESS_PERCENT
        );

        log::info!("[LED] red ON");
        self.set_red(true)?;
        self.red_on = true;
        FreeRtos::delay_ms(250);
        self.set_red(false)?;
        self.red_on = false;

        log::info!("[LED] green ON");
        self.set_green(true)?;
        self.green_on = true;
        FreeRtos::delay_ms(250);
        self.set_green(false)?;
        self.green_on = false;

        log::info!("[LED] startup test complete; both LEDs OFF");
        Ok(())
    }

    /// Keep the red LED on only while the pager is armed.
    pub fn set_armed(&mut self, armed: bool) -> Result<(), EspError> {
        if self.red_on == armed {
            return Ok(());
        }
        self.set_red(armed)?;
        self.red_on = armed;
        log::info!(
            "[LED] red {} ({})",
            if armed { "ON" } else { "OFF" },
            if armed { "ARMED" } else { "not armed" }
        );
        Ok(())
    }

    /// Light the green LED while reading or writing files on the SD card.
    pub fn set_storage_activity(&mut self, active: bool) -> Result<(), EspError> {
        if self.green_on == active {
            return Ok(());
        }
        self.set_green(active)?;
        self.green_on = active;
        log::info!(
            "[LED] green {} (SD file I/O)",
            if active { "ON" } else { "OFF" }
        );
        Ok(())
    }

    fn set_red(&mut self, on: bool) -> Result<(), EspError> {
        let duty = if on {
            self.red.get_max_duty() * LED_BRIGHTNESS_PERCENT / 100
        } else {
            0
        };
        self.red.set_duty(duty)
    }

    fn set_green(&mut self, on: bool) -> Result<(), EspError> {
        let duty = if on {
            self.green.get_max_duty() * LED_BRIGHTNESS_PERCENT / 100
        } else {
            0
        };
        self.green.set_duty(duty)
    }
}
