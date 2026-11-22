//! Status LEDs on the LOLIN S3 (red GPIO1, green GPIO2).

use esp_idf_svc::hal::{
    delay::FreeRtos,
    gpio::OutputPin,
    ledc::{config::TimerConfig, LedcChannel, LedcDriver, LedcTimer, LedcTimerDriver, LowSpeed},
    units::FromValueType,
};
use esp_idf_svc::sys::EspError;

const LED_BRIGHTNESS_PERCENT: u32 = 5;

pub struct StatusLeds<'d> {
    red: LedcDriver<'d>,
    green: LedcDriver<'d>,
    // Keep the timer alive for both PWM channels; place it last so it drops last.
    _timer: LedcTimerDriver<'d, esp_idf_svc::hal::ledc::LowSpeed>,
    red_on: bool,
    green_on: bool,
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
