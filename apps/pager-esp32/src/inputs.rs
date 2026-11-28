//! Debounced active-low buttons for the LOLIN S3 pager.

use std::time::Instant;
use std::{
    sync::{
        atomic::{AtomicBool, AtomicUsize, Ordering},
        mpsc::{self, Receiver},
        Arc,
    },
    thread,
};

use esp_idf_svc::hal::gpio::{Gpio15, Gpio16, Gpio17, Gpio4, Gpio7, Input, PinDriver, Pull};
use esp_idf_svc::sys::EspError;
use pager_core::Debouncer;

const DEBOUNCE_MS: u64 = 30;
const BUTTON_SCAN_INTERVAL_MS: u32 = 5;

#[derive(Debug)]
pub struct ButtonPress {
    /// Button index in the hardware array: joystick, BTN1, BTN2, BTN3, BTN4.
    pub index: usize,
    /// True when BTN3 consumed an available alarm acknowledgement.
    pub acknowledged_alarm: bool,
    pub accepted_at: Instant,
}

pub struct Button<'d> {
    name: &'static str,
    pin: u8,
    input: PinDriver<'d, Input>,
    debouncer: Debouncer,
    started_at: Instant,
    last_polled_at: Instant,
}

impl<'d> Button<'d> {
    fn new(
        name: &'static str,
        pin_number: u8,
        pin: impl esp_idf_svc::hal::gpio::InputPin + 'd,
    ) -> Result<Self, EspError> {
        let input = PinDriver::input(pin, Pull::Up)?;
        let pressed = input.is_low();
        let started_at = Instant::now();
        log::info!(
            "[BUTTON] {} GPIO{} initial={} active_low=true",
            name,
            pin_number,
            state_name(pressed)
        );
        Ok(Self {
            name,
            pin: pin_number,
            input,
            debouncer: Debouncer::new(pressed, DEBOUNCE_MS, 0),
            started_at,
            last_polled_at: started_at,
        })
    }

    /// Poll with a caller label so input starvation during LCD work is visible.
    pub fn poll_with_context(&mut self, context: &str) -> bool {
        let sampled_at = Instant::now();
        let poll_gap_ms = sampled_at.duration_since(self.last_polled_at).as_millis();
        self.last_polled_at = sampled_at;
        let sampled_pressed = self.input.is_low();
        let now_ms = sampled_at.duration_since(self.started_at).as_millis() as u64;
        let transition = self.debouncer.sample(sampled_pressed, now_ms);
        if poll_gap_ms >= 50 {
            log::warn!(
                "[BUTTON] {} polling gap={}ms context={}; a short press in this gap may be missed",
                self.name,
                poll_gap_ms,
                context
            );
        }
        if let Some(pressed) = transition {
            if pressed {
                log::info!(
                    "[BUTTON] {} GPIO{} press accepted context={} debounce_ms={}",
                    self.name,
                    self.pin,
                    context,
                    now_ms.saturating_sub(self.debouncer.candidate_since_ms())
                );
            }
            pressed
        } else {
            false
        }
    }
}

pub fn create_buttons<'d>(
    joystick: Gpio4<'d>,
    btn1: Gpio7<'d>,
    btn2: Gpio15<'d>,
    btn3: Gpio16<'d>,
    btn4: Gpio17<'d>,
) -> Result<[Button<'d>; 5], EspError> {
    Ok([
        Button::new("JOYSTICK", 4, joystick)?,
        Button::new("BTN1", 7, btn1)?,
        Button::new("BTN2", 15, btn2)?,
        Button::new("BTN3", 16, btn3)?,
        Button::new("BTN4", 17, btn4)?,
    ])
}

/// Scan every physical button independently from LCD, NVR, and storage work.
pub fn spawn_button_scanner(
    mut buttons: [Button<'static>; 5],
    acknowledge_available: Arc<AtomicBool>,
    acknowledge_pending: Arc<AtomicBool>,
    pending_events: Arc<AtomicUsize>,
    on_acknowledge: impl Fn() + Send + 'static,
) -> Result<Receiver<ButtonPress>, std::io::Error> {
    let (sender, receiver) = mpsc::channel();
    thread::Builder::new()
        .name("pager-buttons".to_owned())
        .stack_size(4 * 1024)
        .spawn(move || {
            log::info!(
                "[INPUT] button scanner started interval={}ms debounce={}ms",
                BUTTON_SCAN_INTERVAL_MS,
                DEBOUNCE_MS
            );
            loop {
                for (index, button) in buttons.iter_mut().enumerate() {
                    if !button.poll_with_context("scanner") {
                        continue;
                    }

                    let acknowledged_alarm = index == 3
                        && acknowledge_available
                            .compare_exchange(true, false, Ordering::AcqRel, Ordering::Acquire)
                            .is_ok();
                    if acknowledged_alarm {
                        acknowledge_pending.store(true, Ordering::Release);
                        log::info!("[INPUT] BTN3 scanner latched ACK; muting before UI dispatch");
                        on_acknowledge();
                    }
                    pending_events.fetch_add(1, Ordering::Release);
                    if sender
                        .send(ButtonPress {
                            index,
                            acknowledged_alarm,
                            accepted_at: Instant::now(),
                        })
                        .is_err()
                    {
                        pending_events.fetch_sub(1, Ordering::AcqRel);
                        log::error!("[INPUT] button event receiver closed; scanner stopped");
                        return;
                    }
                }
                esp_idf_svc::hal::delay::FreeRtos::delay_ms(BUTTON_SCAN_INTERVAL_MS);
            }
        })?;
    Ok(receiver)
}

fn state_name(pressed: bool) -> &'static str {
    if pressed {
        "PRESSED"
    } else {
        "RELEASED"
    }
}
