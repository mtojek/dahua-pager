//! Background pager alarm audio output through the MAX98357A I2S amplifier.

use esp_idf_svc::hal::{
    gpio::{AnyIOPin, Gpio21, Gpio45, Gpio47, Gpio48, Output, PinDriver},
    i2s::{
        config::{DataBitWidth, StdConfig},
        I2sDriver, I2sTx, I2S0,
    },
};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};

const SAMPLE_RATE: u32 = pager_core::ALARM_SAMPLE_RATE;
const ALARM_GAIN: u8 = 2;
const CYCLE_FRAMES: usize = SAMPLE_RATE as usize * pager_core::ALARM_CYCLE_SECONDS;
const CHUNK_FRAMES: usize = 128;

pub struct AlarmAudio {
    sounding: Arc<AtomicBool>,
    amplifier_enable: Arc<Mutex<PinDriver<'static, Output>>>,
}

impl AlarmAudio {
    pub fn new(
        i2s: I2S0<'static>,
        bclk: Gpio48<'static>,
        data: Gpio47<'static>,
        ws: Gpio45<'static>,
        amplifier_enable: Gpio21<'static>,
    ) -> Result<Self, String> {
        let mut amplifier_enable = PinDriver::output(amplifier_enable)
            .map_err(|error| format!("MAX98357A enable GPIO setup failed: {error}"))?;
        amplifier_enable
            .set_low()
            .map_err(|error| format!("MAX98357A could not be muted at startup: {error}"))?;
        let amplifier_enable = Arc::new(Mutex::new(amplifier_enable));
        let config = StdConfig::philips(SAMPLE_RATE, DataBitWidth::Bits16);
        let i2s = I2sDriver::<I2sTx>::new_std_tx(i2s, &config, bclk, data, AnyIOPin::none(), ws)
            .map_err(|error| format!("I2S TX initialization failed: {error}"))?;
        let sounding = Arc::new(AtomicBool::new(false));
        let worker_sounding = Arc::clone(&sounding);
        let worker_amplifier_enable = Arc::clone(&amplifier_enable);
        std::thread::Builder::new()
            .name("pager-audio".to_owned())
            .stack_size(6 * 1024)
            .spawn(move || audio_worker(i2s, worker_amplifier_enable, worker_sounding))
            .map_err(|_| "pager audio worker could not start".to_owned())?;
        log::info!(
            "[AUDIO] MAX98357A alarm output ready; I2S0={} Hz; gain={}x; idle and muted at startup",
            SAMPLE_RATE,
            ALARM_GAIN
        );
        Ok(Self {
            sounding,
            amplifier_enable,
        })
    }

    pub fn set_sounding(&self, sounding: bool) {
        self.sounding.store(sounding, Ordering::Release);
        if !sounding {
            if set_amplifier_enabled(&self.amplifier_enable, false, None) {
                log::info!("[AUDIO] amplifier muted synchronously");
            }
        }
    }
}

fn audio_worker(
    mut i2s: I2sDriver<'static, I2sTx>,
    amplifier_enable: Arc<Mutex<PinDriver<'static, Output>>>,
    sounding: Arc<AtomicBool>,
) {
    let mut was_sounding = false;
    let mut frame_index = 0_usize;
    let mut samples = [0_i16; CHUNK_FRAMES * 2];

    loop {
        if !sounding.load(Ordering::Acquire) {
            if was_sounding {
                if let Err(error) = i2s.tx_disable() {
                    log::error!("[AUDIO] I2S mute failed: {error}");
                }
                set_amplifier_enabled(&amplifier_enable, false, None);
                was_sounding = false;
                frame_index = 0;
            }
            esp_idf_svc::hal::delay::FreeRtos::delay_ms(20);
            continue;
        }

        if !was_sounding {
            if !set_amplifier_enabled(&amplifier_enable, true, Some(&sounding)) {
                esp_idf_svc::hal::delay::FreeRtos::delay_ms(250);
                continue;
            }
            if let Err(error) = i2s.tx_enable() {
                log::error!("[AUDIO] I2S TX enable failed: {error}");
                set_amplifier_enabled(&amplifier_enable, false, None);
                esp_idf_svc::hal::delay::FreeRtos::delay_ms(250);
                continue;
            }
            was_sounding = true;
            frame_index = 0;
            log::info!("[AUDIO] alarm pattern started");
        }

        for frame in 0..CHUNK_FRAMES {
            let sample = pager_core::amplify_alarm_sample(
                pager_core::pager_alarm_sample(frame_index + frame),
                ALARM_GAIN,
            );
            samples[frame * 2] = sample;
            samples[frame * 2 + 1] = sample;
        }
        let bytes = unsafe {
            std::slice::from_raw_parts(
                samples.as_ptr().cast::<u8>(),
                samples.len() * std::mem::size_of::<i16>(),
            )
        };
        if let Err(error) = i2s.write_all(bytes, 100) {
            log::error!("[AUDIO] I2S alarm output failed: {error}");
            let _ = i2s.tx_disable();
            set_amplifier_enabled(&amplifier_enable, false, None);
            was_sounding = false;
            esp_idf_svc::hal::delay::FreeRtos::delay_ms(250);
            continue;
        }
        frame_index = (frame_index + CHUNK_FRAMES) % CYCLE_FRAMES;
    }
}

fn set_amplifier_enabled(
    amplifier_enable: &Mutex<PinDriver<'static, Output>>,
    enabled: bool,
    sounding: Option<&AtomicBool>,
) -> bool {
    let mut amplifier_enable = amplifier_enable
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if enabled && !sounding.is_some_and(|sounding| sounding.load(Ordering::Acquire)) {
        return false;
    }
    let result = if enabled {
        amplifier_enable.set_high()
    } else {
        amplifier_enable.set_low()
    };
    if let Err(error) = result {
        log::error!(
            "[AUDIO] amplifier {} failed: {error}",
            if enabled { "enable" } else { "mute" }
        );
        return false;
    }
    true
}
