//! Minimal ILI9488 bring-up for the LOLIN S3 display wiring from `crd-esp32`.

use embedded_graphics::{
    pixelcolor::Rgb565,
    prelude::{Point, RgbColor},
};
use esp_idf_svc::{
    hal::{
        delay::FreeRtos,
        gpio::{AnyOutputPin, Input, InputPin, Output, OutputPin, PinDriver, Pull},
        spi::{config, Dma, SpiDeviceDriver, SpiDriver, SpiDriverConfig, SPI2},
        units::FromValueType,
    },
    sys::EspError,
};
use pager_core::Pager;
use pager_core::Rectangle;
use pager_ui::{
    AreaEditorVisualState, ConnectionStatus, Rgb565Tile, Ui, AREA_CELL_BUFFER_PIXELS, AREA_COLUMNS,
    AREA_IMAGE_HEIGHT, AREA_IMAGE_WIDTH, AREA_ROWS, RENDER_TILE_HEIGHT, RENDER_TILE_PIXELS,
};
use std::sync::Arc;

const WIDTH: usize = 480;
const HEIGHT: usize = 320;
const SPI_CLOCK_MHZ: u32 = 40;
const SPI_WRITE_ROWS: usize = 2;
pub const SPI_TRANSFER_BUFFER_SIZE: usize = WIDTH * 3 * SPI_WRITE_ROWS;
const TOUCH_CLOCK_MHZ: u32 = 1;
const TOUCH_MIN: u16 = 200;
const TOUCH_MAX: u16 = 3900;
const TOUCH_SAMPLES: u32 = 8;

pub struct Lcd<'d> {
    spi: SpiDeviceDriver<'d, Arc<SpiDriver<'d>>>,
    touch_spi: SpiDeviceDriver<'d, Arc<SpiDriver<'d>>>,
    cs: PinDriver<'d, Output>,
    dc: PinDriver<'d, Output>,
    reset: PinDriver<'d, Output>,
    backlight: PinDriver<'d, Output>,
    touch_cs: PinDriver<'d, Output>,
    touch_irq: PinDriver<'d, Input>,
    last_touch_log: Option<(i32, i32)>,
    touch_irq_was_low: bool,
    touch_invalid_sample_logged: bool,
}

impl<'d> Lcd<'d> {
    // Keep every board pin explicit at the hardware construction boundary.
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        spi_peripheral: SPI2<'d>,
        sck: impl OutputPin + 'd,
        mosi: impl OutputPin + 'd,
        miso: impl InputPin + 'd,
        cs_pin: impl OutputPin + 'd,
        dc_pin: impl OutputPin + 'd,
        reset_pin: impl OutputPin + 'd,
        backlight_pin: impl OutputPin + 'd,
        touch_cs_pin: impl OutputPin + 'd,
        touch_irq_pin: impl InputPin + 'd,
    ) -> Result<Self, EspError> {
        let driver = Arc::new(SpiDriver::new::<SPI2>(
            spi_peripheral,
            sck,
            mosi,
            Some(miso),
            &SpiDriverConfig::new().dma(Dma::Auto(4096)),
        )?);
        let lcd_config = config::Config::new()
            .baudrate(SPI_CLOCK_MHZ.MHz().into())
            .write_only(true);
        let touch_config = config::Config::new().baudrate(TOUCH_CLOCK_MHZ.MHz().into());
        let spi = SpiDeviceDriver::new(
            Arc::clone(&driver),
            Option::<AnyOutputPin>::None,
            &lcd_config,
        )?;
        let touch_spi = SpiDeviceDriver::new(driver, Option::<AnyOutputPin>::None, &touch_config)?;

        let mut cs = PinDriver::output(cs_pin)?;
        let mut dc = PinDriver::output(dc_pin)?;
        let reset = PinDriver::output(reset_pin)?;
        let backlight = PinDriver::output(backlight_pin)?;
        let mut touch_cs = PinDriver::output(touch_cs_pin)?;
        let touch_irq = PinDriver::input(touch_irq_pin, Pull::Up)?;

        cs.set_high()?;
        dc.set_high()?;
        touch_cs.set_high()?;
        log::info!(
            "[TOUCH] XPT2046 ready CS=GPIO8 IRQ=GPIO18 MISO=GPIO13 SPI={} MHz IRQ={}",
            TOUCH_CLOCK_MHZ,
            if touch_irq.is_high() { "HIGH" } else { "LOW" }
        );

        Ok(Self {
            spi,
            touch_spi,
            cs,
            dc,
            reset,
            backlight,
            touch_cs,
            touch_irq,
            last_touch_log: None,
            touch_irq_was_low: false,
            touch_invalid_sample_logged: false,
        })
    }

    /// Poll the XPT2046; return true on the first valid sample of a touch.
    pub fn poll_touch(&mut self) -> Result<Option<Point>, EspError> {
        let irq_high = self.touch_irq.is_high();
        if irq_high {
            if self.touch_irq_was_low {
                self.touch_irq_was_low = false;
            }
            self.last_touch_log = None;
            self.touch_invalid_sample_logged = false;
            return Ok(None);
        }

        if !irq_high && !self.touch_irq_was_low {
            log::debug!("[TOUCH] IRQ=LOW; reading XPT2046");
            self.touch_irq_was_low = true;
        }

        self.cs.set_high()?;
        self.touch_cs.set_low()?;
        let sample = (|| {
            self.read_touch_12bit(0xD0)?; // Discard first conversion after IRQ
            let mut sum_x = 0_u32;
            let mut sum_y = 0_u32;
            for _ in 0..TOUCH_SAMPLES {
                sum_x += u32::from(self.read_touch_12bit(0xD0)?);
                sum_y += u32::from(self.read_touch_12bit(0x90)?);
            }
            Ok::<_, EspError>((
                (sum_x / TOUCH_SAMPLES) as u16,
                (sum_y / TOUCH_SAMPLES) as u16,
            ))
        })();
        let release_result = self.touch_cs.set_high();
        let (raw_x, raw_y) = sample?;
        release_result?;

        if raw_x < 100 || raw_y < 100 {
            if !self.touch_invalid_sample_logged {
                log::warn!(
                    "[TOUCH] raw sample below threshold raw_x={} raw_y={}; check MISO/CS wiring",
                    raw_x,
                    raw_y
                );
                self.touch_invalid_sample_logged = true;
            }
            return Ok(self.last_touch_log.map(|(x, y)| Point::new(x, y)));
        }
        self.touch_invalid_sample_logged = false;

        let x = map_clamped(raw_y, TOUCH_MIN, TOUCH_MAX, (WIDTH - 1) as i32, 0);
        let y = map_clamped(raw_x, TOUCH_MIN, TOUCH_MAX, 0, (HEIGHT - 1) as i32);
        let should_log = self
            .last_touch_log
            .is_none_or(|(last_x, last_y)| (x - last_x).abs() >= 8 || (y - last_y).abs() >= 8);
        if should_log {
            log::debug!(
                "[TOUCH] PRESSED raw_x={} raw_y={} -> screen_x={} screen_y={}",
                raw_x,
                raw_y,
                x,
                y
            );
            self.last_touch_log = Some((x, y));
        }
        Ok(Some(Point::new(x, y)))
    }

    fn read_touch_12bit(&mut self, command: u8) -> Result<u16, EspError> {
        self.touch_spi.write(&[command])?;
        let mut response = [0_u8; 2];
        self.touch_spi.transfer(&mut response, &[0, 0])?;
        Ok((u16::from_be_bytes(response) >> 3) & 0x0FFF)
    }

    pub fn initialize(&mut self) -> Result<(), EspError> {
        log::info!("[LCD] resetting ILI9488; pins CS=3 DC=10 RST=9 BL=14 SCK=12 MOSI=11");
        self.backlight.set_low()?;
        self.reset.set_high()?;
        FreeRtos::delay_ms(50);
        self.reset.set_low()?;
        FreeRtos::delay_ms(100);
        self.reset.set_high()?;
        FreeRtos::delay_ms(200);

        log::info!(
            "[LCD] sending ILI9488 initialization sequence at {} MHz, RGB666",
            SPI_CLOCK_MHZ
        );
        self.initialize_panel()?;
        self.backlight.set_high()?;
        log::info!("[LCD] panel initialized; ready for pager UI");
        Ok(())
    }

    /// Refresh only mask cells and cursor cells that changed during area editing.
    pub fn render_area_editor_changes(
        &mut self,
        ui: &Ui,
        previous: &AreaEditorVisualState,
        current: &AreaEditorVisualState,
        cell_buffer: &mut [Rgb565; AREA_CELL_BUFFER_PIXELS],
        transfer_buffer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<bool, EspError> {
        if previous.camera_index != current.camera_index {
            return Ok(false);
        }

        for row in 0..AREA_ROWS {
            for col in 0..AREA_COLUMNS {
                let cell = (row, col);
                let mask_changed = previous.mask[row][col] != current.mask[row][col];
                let cursor_changed = previous.cursor != current.cursor
                    && (cell == previous.cursor || cell == current.cursor);
                if !mask_changed && !cursor_changed {
                    continue;
                }

                let Some((cell_width, cell_height)) =
                    ui.render_area_editor_cell_pixels(row, col, cell_buffer)
                else {
                    return Ok(false);
                };
                let x = 16 + col * AREA_IMAGE_WIDTH as usize / AREA_COLUMNS;
                let y = 34 + row * AREA_IMAGE_HEIGHT as usize / AREA_ROWS;
                self.write_rgb565_rect(
                    x,
                    y,
                    cell_width,
                    cell_height,
                    &cell_buffer[..cell_width * cell_height],
                    transfer_buffer,
                )?;
            }
        }
        Ok(true)
    }

    /// Write one already-decoded row of the alarm snapshot without repainting
    /// the rest of the LCD.
    pub fn render_snapshot_row(
        &mut self,
        row: usize,
        pixels: &[Rgb565],
        transfer_buffer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<(), EspError> {
        if pixels.len() != AREA_IMAGE_WIDTH as usize || row >= AREA_IMAGE_HEIGHT as usize {
            return Ok(());
        }
        self.write_rgb565_rect(
            16,
            36 + row,
            AREA_IMAGE_WIDTH as usize,
            1,
            pixels,
            transfer_buffer,
        )
    }

    /// Write one decoded Area Settings row. The editor image starts two pixels
    /// higher than the alarm/history preview.
    pub fn render_area_snapshot_row(
        &mut self,
        row: usize,
        pixels: &[Rgb565],
        transfer_buffer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<(), EspError> {
        if pixels.len() != AREA_IMAGE_WIDTH as usize || row >= AREA_IMAGE_HEIGHT as usize {
            return Ok(());
        }
        self.write_rgb565_rect(
            16,
            34 + row,
            AREA_IMAGE_WIDTH as usize,
            1,
            pixels,
            transfer_buffer,
        )
    }

    /// Draw the alarm's detection box over a snapshot that was already
    /// streamed to the LCD, without repainting the complete UI.
    pub fn render_alarm_rectangle(
        &mut self,
        rectangle: Rectangle,
        transfer_buffer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<(), EspError> {
        let image_left = 16_usize;
        let image_top = 36_usize;
        let left = image_left + usize::from(rectangle.left) * AREA_IMAGE_WIDTH as usize / 8192;
        let top = image_top + usize::from(rectangle.top) * AREA_IMAGE_HEIGHT as usize / 8192;
        let width = ((usize::from(rectangle.right.saturating_sub(rectangle.left))
            * AREA_IMAGE_WIDTH as usize
            / 8192)
            .max(1))
        .min(AREA_IMAGE_WIDTH as usize);
        let height = ((usize::from(rectangle.bottom.saturating_sub(rectangle.top))
            * AREA_IMAGE_HEIGHT as usize
            / 8192)
            .max(1))
        .min(AREA_IMAGE_HEIGHT as usize);
        let left = left.min(image_left + AREA_IMAGE_WIDTH as usize - width);
        let top = top.min(image_top + AREA_IMAGE_HEIGHT as usize - height);
        let stroke = 2_usize.min(width).min(height);
        let red = Rgb565::new(31, 8, 4);

        let horizontal = vec![red; width * stroke];
        self.write_rgb565_rect(left, top, width, stroke, &horizontal, transfer_buffer)?;
        self.write_rgb565_rect(
            left,
            top + height - stroke,
            width,
            stroke,
            &horizontal,
            transfer_buffer,
        )?;

        let vertical = vec![red; stroke * height];
        self.write_rgb565_rect(left, top, stroke, height, &vertical, transfer_buffer)?;
        self.write_rgb565_rect(
            left + width - stroke,
            top,
            stroke,
            height,
            &vertical,
            transfer_buffer,
        )
    }

    /// Refresh the control legend without repainting an alarm snapshot.
    pub fn render_button_legend(
        &mut self,
        ui: &Ui,
        tile_buffer: &mut [Rgb565; RENDER_TILE_PIXELS],
        transfer_buffer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<(), EspError> {
        let top = HEIGHT - RENDER_TILE_HEIGHT as usize;
        {
            let mut tile = Rgb565Tile::new(tile_buffer, top as u32)
                .expect("bottom LCD tile geometry is fixed and validated");
            match ui.render_button_legend_region(&mut tile) {
                Ok(()) => {}
                Err(never) => match never {},
            }
        }
        self.write_rgb565_tile(top, tile_buffer, transfer_buffer)
    }

    /// Render the shared UI through a bounded row buffer instead of a full frame buffer.
    pub fn render_ui(
        &mut self,
        ui: &Ui,
        pager: &Pager,
        connection: ConnectionStatus,
        time: &str,
        tile_buffer: &mut [Rgb565; RENDER_TILE_PIXELS],
        transfer_buffer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
        mut interrupt: impl FnMut() -> bool,
    ) -> Result<bool, EspError> {
        let started_at = std::time::Instant::now();
        log::debug!(
            "[LCD] full redraw begin screen={:?} asleep={}",
            ui.screen,
            ui.is_asleep()
        );
        for row_start in (0..HEIGHT).step_by(RENDER_TILE_HEIGHT as usize) {
            if interrupt() {
                log::debug!(
                    "[LCD] full redraw interrupted screen={:?} elapsed_ms={}",
                    ui.screen,
                    started_at.elapsed().as_millis()
                );
                return Ok(false);
            }
            {
                let mut tile = Rgb565Tile::new(tile_buffer, row_start as u32)
                    .expect("LCD tile geometry is fixed and validated");
                match ui.render(&mut tile, pager, connection, time) {
                    Ok(()) => {}
                    Err(never) => match never {},
                }
            }
            self.write_rgb565_tile(row_start, tile_buffer, transfer_buffer)?;

            // Let the FreeRTOS idle task run between CPU-heavy tile renders.
            // `std::thread::sleep` may busy-wait for short delays on ESP-IDF.
            FreeRtos::delay_ms(1);
        }

        // The panel can occasionally remain black after an awake redraw, so
        // reassert visibility. Sleep also turns off the physical backlight.
        if ui.is_asleep() {
            self.backlight.set_low()?;
        } else {
            self.command(0x29)?; // ILI9488 Display ON
            self.backlight.set_high()?;
        }

        log::info!(
            "[LCD] full redraw complete screen={:?} asleep={} elapsed_ms={}",
            ui.screen,
            ui.is_asleep(),
            started_at.elapsed().as_millis()
        );
        Ok(true)
    }

    fn initialize_panel(&mut self) -> Result<(), EspError> {
        self.command(0x28)?; // Display off
        self.command_data(0xF7, &[0xA9, 0x51, 0x2C, 0x82])?;
        self.command_data(0xC0, &[0x0F, 0x0F])?;
        self.command_data(0xC1, &[0x47])?;
        self.command_data(0xC5, &[0x00, 0x4D, 0x80])?;
        self.command_data(0xB1, &[0xB0, 0x11])?;
        self.command_data(0xB4, &[0x02])?;
        self.command_data(0x36, &[0xE8])?; // Landscape, BGR
        self.command_data(0x3A, &[0x66])?; // 18-bit RGB666
        self.command(0x21)?; // Display inversion
        self.command_data(0xE9, &[0x00])?;
        self.command_data(0xF7, &[0xA9, 0x51, 0x2C, 0x82])?;
        self.command_data(
            0xE0,
            &[
                0x00, 0x07, 0x0B, 0x03, 0x0F, 0x05, 0x30, 0x56, 0x47, 0x04, 0x0B, 0x0A, 0x2D, 0x37,
                0x0F,
            ],
        )?;
        self.command_data(
            0xE1,
            &[
                0x00, 0x0E, 0x13, 0x04, 0x11, 0x07, 0x39, 0x45, 0x50, 0x07, 0x10, 0x0D, 0x32, 0x36,
                0x0F,
            ],
        )?;
        self.command(0x11)?; // Sleep out
        FreeRtos::delay_ms(200);
        self.command(0x29)?; // Display on
        FreeRtos::delay_ms(100);
        Ok(())
    }

    fn command(&mut self, command: u8) -> Result<(), EspError> {
        self.command_data(command, &[])
    }

    fn command_data(&mut self, command: u8, data: &[u8]) -> Result<(), EspError> {
        self.cs.set_low()?;
        let result = (|| {
            self.dc.set_low()?;
            self.spi.write(&[command])?;
            if !data.is_empty() {
                self.dc.set_high()?;
                self.spi.write(data)?;
            }
            Ok(())
        })();
        let release_result = self.cs.set_high();
        result?;
        release_result?;
        Ok(())
    }

    fn set_window(&mut self, x0: u16, y0: u16, x1: u16, y1: u16) -> Result<(), EspError> {
        self.command_data(
            0x2A,
            &[(x0 >> 8) as u8, x0 as u8, (x1 >> 8) as u8, x1 as u8],
        )?;
        self.command_data(
            0x2B,
            &[(y0 >> 8) as u8, y0 as u8, (y1 >> 8) as u8, y1 as u8],
        )?;
        self.command(0x2C)
    }

    fn write_rgb565_tile(
        &mut self,
        y0: usize,
        pixels: &[Rgb565],
        transfer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<(), EspError> {
        let y1 = y0 + RENDER_TILE_HEIGHT as usize;
        self.set_window(0, y0 as u16, (WIDTH - 1) as u16, (y1 - 1) as u16)?;

        self.cs.set_low()?;
        let result = (|| {
            self.dc.set_high()?;
            for rows in pixels.chunks_exact(WIDTH * SPI_WRITE_ROWS) {
                for (transfer_row, row) in rows.chunks_exact(WIDTH).enumerate() {
                    let row_offset = transfer_row * WIDTH * 3;
                    for (pixel_index, pixel) in row.iter().enumerate() {
                        let offset = row_offset + pixel_index * 3;
                        transfer[offset] = pixel.r() << 3;
                        transfer[offset + 1] = pixel.g() << 2;
                        transfer[offset + 2] = pixel.b() << 3;
                    }
                }
                self.spi.write(&transfer[..])?;
            }
            Ok(())
        })();
        let release_result = self.cs.set_high();
        result?;
        release_result?;
        Ok(())
    }

    fn write_rgb565_rect(
        &mut self,
        x: usize,
        y: usize,
        width: usize,
        height: usize,
        pixels: &[Rgb565],
        transfer: &mut [u8; SPI_TRANSFER_BUFFER_SIZE],
    ) -> Result<(), EspError> {
        debug_assert_eq!(pixels.len(), width * height);
        debug_assert!(pixels.len() * 3 <= transfer.len());
        self.set_window(
            x as u16,
            y as u16,
            (x + width - 1) as u16,
            (y + height - 1) as u16,
        )?;

        for (index, pixel) in pixels.iter().enumerate() {
            let offset = index * 3;
            transfer[offset] = pixel.r() << 3;
            transfer[offset + 1] = pixel.g() << 2;
            transfer[offset + 2] = pixel.b() << 3;
        }

        self.cs.set_low()?;
        let result = (|| {
            self.dc.set_high()?;
            self.spi.write(&transfer[..pixels.len() * 3])
        })();
        let release_result = self.cs.set_high();
        result?;
        release_result?;
        Ok(())
    }
}

fn map_clamped(
    value: u16,
    input_min: u16,
    input_max: u16,
    output_min: i32,
    output_max: i32,
) -> i32 {
    let value = value.clamp(input_min, input_max);
    let input_span = i64::from(input_max - input_min);
    let output_span = i64::from(output_max - output_min);
    let mapped = (i64::from(value - input_min) * output_span) / input_span;
    (i64::from(output_min) + mapped) as i32
}
