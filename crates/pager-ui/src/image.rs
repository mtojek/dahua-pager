use embedded_graphics::pixelcolor::Rgb565;
use std::io::Cursor;

#[cfg(target_os = "espidf")]
struct WatchdogFriendlyReader<R> {
    inner: R,
    bytes_since_yield: usize,
}

#[cfg(target_os = "espidf")]
impl<R: std::io::Read> std::io::Read for WatchdogFriendlyReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let bytes_read = self.inner.read(buffer)?;
        self.bytes_since_yield += bytes_read;
        if self.bytes_since_yield >= 16 * 1024 {
            self.bytes_since_yield = 0;
            // 4K snapshots can keep the JPEG worker busy long enough to starve
            // ESP-IDF's idle task watchdog. Yield briefly while consuming input.
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        Ok(bytes_read)
    }
}

/// Decode a JPEG at the smallest supported IDCT scale that still covers the
/// requested size. This keeps 4K NVR snapshots bounded in memory on ESP32.
pub fn decode_jpeg_scaled_rgb24(
    jpeg: &[u8],
    requested_width: u16,
    requested_height: u16,
    max_decoding_buffer_size: usize,
) -> Option<(Vec<u8>, u16, u16)> {
    if requested_width == 0 || requested_height == 0 || max_decoding_buffer_size == 0 {
        return None;
    }
    #[cfg(target_os = "espidf")]
    let reader = WatchdogFriendlyReader {
        inner: Cursor::new(jpeg),
        bytes_since_yield: 0,
    };
    #[cfg(not(target_os = "espidf"))]
    let reader = Cursor::new(jpeg);
    let mut decoder = jpeg_decoder::Decoder::new(reader);
    decoder.set_max_decoding_buffer_size(max_decoding_buffer_size);
    decoder.read_info().ok()?;
    let info = decoder.info()?;
    if info.width == 0 || info.height == 0 {
        return None;
    }
    let (scaled_width, scaled_height) = decoder.scale(requested_width, requested_height).ok()?;
    let pixels = decoder.decode().ok()?;
    let info = decoder.info()?;
    (info.pixel_format == jpeg_decoder::PixelFormat::RGB24
        && info.width == scaled_width
        && info.height == scaled_height
        && pixels.len() == usize::from(info.width) * usize::from(info.height) * 3)
        .then_some((pixels, info.width, info.height))
}

/// Resize interleaved RGB24 pixels to an LCD-sized RGB565 buffer using nearest
/// sampling. Returns `None` for invalid dimensions or buffer lengths.
pub fn resize_rgb24_to_rgb565(
    source: &[u8],
    source_width: usize,
    source_height: usize,
    target_width: usize,
    target_height: usize,
) -> Option<Vec<Rgb565>> {
    let source_pixels = source_width.checked_mul(source_height)?;
    let source_bytes = source_pixels.checked_mul(3)?;
    let target_pixels = target_width.checked_mul(target_height)?;
    if source_width == 0
        || source_height == 0
        || target_width == 0
        || target_height == 0
        || source.len() != source_bytes
    {
        return None;
    }

    let mut output = Vec::with_capacity(target_pixels);
    for y in 0..target_height {
        let source_y = y * source_height / target_height;
        for x in 0..target_width {
            let source_x = x * source_width / target_width;
            let offset = (source_y * source_width + source_x) * 3;
            output.push(Rgb565::new(
                source[offset] >> 3,
                source[offset + 1] >> 2,
                source[offset + 2] >> 3,
            ));
        }
    }
    Some(output)
}

#[cfg(test)]
mod tests {
    use super::{decode_jpeg_scaled_rgb24, resize_rgb24_to_rgb565};
    use embedded_graphics::{pixelcolor::Rgb565, prelude::RgbColor};

    #[test]
    fn resizes_rgb24_to_rgb565_with_nearest_sampling() {
        let source = [255, 0, 0, 0, 255, 0, 0, 0, 255, 255, 255, 255];
        let output = resize_rgb24_to_rgb565(&source, 2, 2, 2, 2).unwrap();
        assert_eq!(
            output,
            [Rgb565::RED, Rgb565::GREEN, Rgb565::BLUE, Rgb565::WHITE]
        );

        let enlarged = resize_rgb24_to_rgb565(&source, 2, 2, 4, 4).unwrap();
        assert_eq!(enlarged.len(), 16);
        assert_eq!(enlarged[0], Rgb565::RED);
        assert_eq!(enlarged[3], Rgb565::GREEN);
        assert_eq!(enlarged[15], Rgb565::WHITE);
    }

    #[test]
    fn rejects_invalid_rgb24_geometry_or_input_length() {
        assert!(resize_rgb24_to_rgb565(&[], 0, 1, 1, 1).is_none());
        assert!(resize_rgb24_to_rgb565(&[0; 5], 2, 1, 1, 1).is_none());
    }

    #[test]
    fn decodes_4k_jpeg_at_eighth_scale_with_a_bounded_buffer() {
        const WIDTH: u16 = 3_840;
        const HEIGHT: u16 = 2_160;
        const TARGET_WIDTH: u16 = 448;
        const TARGET_HEIGHT: u16 = 252;

        let mut rgb = vec![0_u8; usize::from(WIDTH) * usize::from(HEIGHT) * 3];
        for (index, component) in rgb.iter_mut().enumerate() {
            *component = [70, 120, 180][index % 3];
        }
        let mut jpeg = Vec::new();
        image::codecs::jpeg::JpegEncoder::new(&mut jpeg)
            .encode(
                &rgb,
                u32::from(WIDTH),
                u32::from(HEIGHT),
                image::ExtendedColorType::Rgb8,
            )
            .unwrap();
        drop(rgb);

        let (decoded, width, height) =
            decode_jpeg_scaled_rgb24(&jpeg, TARGET_WIDTH, TARGET_HEIGHT, 2 * 1024 * 1024)
                .expect("4K JPEG should decode at reduced scale");
        assert_eq!((width, height), (480, 270));
        assert_eq!(decoded.len(), 480 * 270 * 3);
    }
}
