use embedded_graphics::pixelcolor::Rgb565;
use std::io::Cursor;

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

    // Source X is identical for every output row. Precompute the nearest
    // samples once instead of performing an integer divide for every pixel.
    let source_xs = (0..target_width)
        .map(|x| x * source_width / target_width)
        .collect::<Vec<_>>();
    let mut output = Vec::with_capacity(target_pixels);
    for y in 0..target_height {
        let source_row = (y * source_height / target_height) * source_width * 3;
        for &source_x in &source_xs {
            let offset = source_row + source_x * 3;
            output.push(Rgb565::new(
                source[offset] >> 3,
                source[offset + 1] >> 2,
                source[offset + 2] >> 3,
            ));
        }
    }
    Some(output)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgb565BlockGeometry {
    pub source_width: usize,
    pub source_height: usize,
    pub block_y: usize,
    pub block_height: usize,
    pub target_width: usize,
    pub target_height: usize,
    pub target_y: usize,
}

/// Incrementally downsamples RGB565-LE blocks with a box filter. Each target
/// pixel averages the source pixels mapped to it, avoiding the aliasing caused
/// by picking a single pixel from large 4K-to-LCD reductions.
pub struct Rgb565AreaResizer {
    source_width: usize,
    source_height: usize,
    target_width: usize,
    target_height: usize,
    source_x_ranges: Vec<(usize, usize)>,
    row_sums: Vec<[u32; 3]>,
    row_source_count: usize,
    next_source_y: usize,
    next_target_y: usize,
}

impl Rgb565AreaResizer {
    pub fn new(
        source_width: usize,
        source_height: usize,
        target_width: usize,
        target_height: usize,
    ) -> Option<Self> {
        if source_width == 0
            || source_height == 0
            || target_width == 0
            || target_height == 0
            || source_width < target_width
            || source_height < target_height
        {
            return None;
        }
        source_width.checked_mul(target_width)?;
        source_height.checked_mul(target_height)?;
        let source_x_ranges = (0..target_width)
            .map(|x| {
                let start_numerator = x * source_width;
                let end_numerator = (x + 1) * source_width;
                let start = start_numerator / target_width
                    + usize::from(!start_numerator.is_multiple_of(target_width));
                let end = end_numerator / target_width
                    + usize::from(!end_numerator.is_multiple_of(target_width));
                (start, end)
            })
            .collect();
        Some(Self {
            source_width,
            source_height,
            target_width,
            target_height,
            source_x_ranges,
            row_sums: vec![[0; 3]; target_width],
            row_source_count: 0,
            next_source_y: 0,
            next_target_y: 0,
        })
    }

    /// Consume one sequential source block and return each completed target
    /// row as `(row_index, pixels)`.
    pub fn push_block(
        &mut self,
        source: &[u8],
        block_y: usize,
        block_height: usize,
    ) -> Option<Vec<(usize, Vec<Rgb565>)>> {
        let expected_len = self
            .source_width
            .checked_mul(block_height)?
            .checked_mul(2)?;
        if block_height == 0
            || source.len() != expected_len
            || block_y != self.next_source_y
            || block_y.checked_add(block_height)? > self.source_height
        {
            return None;
        }

        let mut completed = Vec::new();
        for local_y in 0..block_height {
            let source_y = block_y + local_y;
            let target_y = source_y * self.target_height / self.source_height;
            if target_y != self.next_target_y {
                return None;
            }

            let row_offset = local_y * self.source_width * 2;
            for (target_x, &(start, end)) in self.source_x_ranges.iter().enumerate() {
                let sums = &mut self.row_sums[target_x];
                for source_x in start..end {
                    let offset = row_offset + source_x * 2;
                    let pixel = u16::from_le_bytes([source[offset], source[offset + 1]]);
                    sums[0] += u32::from((pixel >> 11) & 0x1f);
                    sums[1] += u32::from((pixel >> 5) & 0x3f);
                    sums[2] += u32::from(pixel & 0x1f);
                }
            }
            self.row_source_count += 1;
            self.next_source_y += 1;

            let target_row_complete = self.next_source_y == self.source_height
                || self.next_source_y * self.target_height / self.source_height != target_y;
            if target_row_complete {
                let row: Vec<Rgb565> = self
                    .row_sums
                    .iter()
                    .zip(&self.source_x_ranges)
                    .map(|(sums, &(start, end))| {
                        let count = (end - start) * self.row_source_count;
                        Rgb565::new(
                            ((sums[0] + count as u32 / 2) / count as u32) as u8,
                            ((sums[1] + count as u32 / 2) / count as u32) as u8,
                            ((sums[2] + count as u32 / 2) / count as u32) as u8,
                        )
                    })
                    .collect();
                if row.len() != self.target_width {
                    return None;
                }
                completed.push((target_y, row));
                self.row_sums.fill([0; 3]);
                self.row_source_count = 0;
                self.next_target_y += 1;
            }
        }
        Some(completed)
    }

    pub fn is_complete(&self) -> bool {
        self.next_source_y == self.source_height && self.next_target_y == self.target_height
    }
}

/// Downsample one RGB565-LE source block to one target row. Returns `None` for
/// invalid geometry and an empty vector when the target row is in another block.
pub fn resize_rgb565_le_block_row(
    source: &[u8],
    geometry: Rgb565BlockGeometry,
) -> Option<Vec<Rgb565>> {
    let Rgb565BlockGeometry {
        source_width,
        source_height,
        block_y,
        block_height,
        target_width,
        target_height,
        target_y,
    } = geometry;
    let expected_len = source_width.checked_mul(block_height)?.checked_mul(2)?;
    if source_width == 0
        || source_height == 0
        || block_height == 0
        || target_width == 0
        || target_height == 0
        || target_y >= target_height
        || source.len() != expected_len
        || block_y.checked_add(block_height)? > source_height
    {
        return None;
    }
    let source_y = target_y.checked_mul(source_height)? / target_height;
    if source_y < block_y || source_y >= block_y + block_height {
        return Some(Vec::new());
    }

    let row_start = (source_y - block_y) * source_width * 2;
    let row = &source[row_start..row_start + source_width * 2];
    Some(
        (0..target_width)
            .map(|target_x| {
                let source_x = target_x * source_width / target_width;
                let offset = source_x * 2;
                let value = u16::from_le_bytes([row[offset], row[offset + 1]]);
                Rgb565::new(
                    ((value >> 11) & 0x1f) as u8,
                    ((value >> 5) & 0x3f) as u8,
                    (value & 0x1f) as u8,
                )
            })
            .collect(),
    )
}

#[cfg(test)]
mod tests {
    use super::{
        Rgb565AreaResizer, Rgb565BlockGeometry, decode_jpeg_scaled_rgb24, resize_rgb24_to_rgb565,
        resize_rgb565_le_block_row,
    };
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
    fn downsamples_rgb565_le_rows_only_when_the_target_row_hits_the_block() {
        let source = [
            0x00, 0xf8, // red
            0xe0, 0x07, // green
            0x1f, 0x00, // blue
            0xff, 0xff, // white
        ];
        let geometry = |target_y| Rgb565BlockGeometry {
            source_width: 2,
            source_height: 4,
            block_y: 0,
            block_height: 2,
            target_width: 2,
            target_height: 4,
            target_y,
        };
        assert_eq!(
            resize_rgb565_le_block_row(&source, geometry(0)).unwrap(),
            [Rgb565::RED, Rgb565::GREEN]
        );
        assert!(
            resize_rgb565_le_block_row(&source, geometry(3))
                .unwrap()
                .is_empty()
        );
        assert!(resize_rgb565_le_block_row(&[0; 7], geometry(0)).is_none());
    }

    #[test]
    fn area_resizer_averages_pixels_across_sequential_blocks() {
        let source = [
            0x00, 0xf8, // red
            0xe0, 0x07, // green
            0x1f, 0x00, // blue
            0xff, 0xff, // white
        ];
        let mut resizer = Rgb565AreaResizer::new(2, 2, 1, 1).unwrap();
        assert!(resizer.push_block(&source[..4], 0, 1).unwrap().is_empty());
        let rows = resizer.push_block(&source[4..], 1, 1).unwrap();
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].0, 0);
        assert_eq!(rows[0].1, [Rgb565::new(16, 32, 16)]);
        assert!(resizer.is_complete());
    }

    #[test]
    fn area_resizer_partitions_uneven_source_width_without_dropping_pixels() {
        let source = [
            0x00, 0xf8, // red
            0x00, 0xf8, // red
            0xe0, 0x07, // green
            0xe0, 0x07, // green
            0x1f, 0x00, // blue
        ];
        let mut resizer = Rgb565AreaResizer::new(5, 1, 3, 1).unwrap();
        let rows = resizer.push_block(&source, 0, 1).unwrap();
        assert_eq!(rows[0].1, [Rgb565::RED, Rgb565::GREEN, Rgb565::BLUE]);
        assert!(resizer.is_complete());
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
