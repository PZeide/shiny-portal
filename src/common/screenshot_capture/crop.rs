use std::{fs::File, io::Write, ops::Range, os::unix::fs::FileExt};

use anyhow::{Context, ensure};
use wayland_client::protocol::wl_output::Transform;

use super::pixels::unpack_shm_pixel;
use crate::common::{
    shell_ipc::CustomRegion,
    wayland_capture::{ShmFormat, Size},
};

pub(super) struct Crop {
    x: Range<u32>,
    y: Range<u32>,
    buffer: Size,
    transform: Transform,
}

impl Crop {
    pub fn new(
        region: &CustomRegion,
        logical: Option<(i32, i32)>,
        scale: u32,
        buffer: Size,
        transform: u32,
    ) -> anyhow::Result<Self> {
        let transform = Transform::try_from(transform)
            .ok()
            .context("unknown frame transform")?;

        let (width, height) = match transform {
            Transform::_90 | Transform::_270 | Transform::Flipped90 | Transform::Flipped270 => {
                (buffer.height, buffer.width)
            }
            _ => (buffer.width, buffer.height),
        };

        // Without xdg-output, wl_output.scale describes the logical-to-pixel ratio.
        let axis = |start, length, logical, pixels| {
            let (num, den) = match logical {
                Some(logical) => (pixels, logical),
                None => (scale, 1),
            };
            pixel_range(start, length, num, den, pixels)
        };

        Ok(Self {
            x: axis(region.x, region.width, logical.map(|s| s.0), width)?,
            y: axis(region.y, region.height, logical.map(|s| s.1), height)?,
            buffer,
            transform,
        })
    }

    pub fn size(&self) -> Size {
        Size {
            width: self.x.end - self.x.start,
            height: self.y.end - self.y.start,
        }
    }

    // Map an upright pixel into the buffer as transformed by the compositor.
    fn buffer_pixel(&self, x: u32, y: u32) -> (u32, u32) {
        let w = self.buffer.width;
        let h = self.buffer.height;
        match self.transform {
            Transform::Normal => (x, y),
            Transform::_90 => (y, h - 1 - x),
            Transform::_180 => (w - 1 - x, h - 1 - y),
            Transform::_270 => (w - 1 - y, x),
            Transform::Flipped => (w - 1 - x, y),
            Transform::Flipped90 => (y, x),
            Transform::Flipped180 => (x, h - 1 - y),
            Transform::Flipped270 => (w - 1 - y, h - 1 - x),
            _ => unreachable!("validated Wayland transform"),
        }
    }

    pub fn write_pixels(
        &self,
        file: &File,
        format: ShmFormat,
        mut out: impl Write,
    ) -> anyhow::Result<()> {
        let (x1, y1) = self.buffer_pixel(self.x.start, self.y.start);
        let (x2, y2) = self.buffer_pixel(self.x.end - 1, self.y.end - 1);
        let (left, top) = (x1.min(x2), y1.min(y2));
        let stride = (x1.abs_diff(x2) as usize + 1) * 4;
        let rows = y1.abs_diff(y2) as usize + 1;
        let mut selected = vec![
            0;
            stride
                .checked_mul(rows)
                .context("screenshot crop too large")?
        ];

        for (i, row) in selected.chunks_exact_mut(stride).enumerate() {
            let offset =
                (u64::from(top) + i as u64) * u64::from(format.stride) + u64::from(left) * 4;
            file.read_exact_at(row, offset)?;
        }

        let mut row = vec![[0; 4]; self.size().width as usize];
        for y in self.y.clone() {
            for (x, pixel) in self.x.clone().zip(&mut row) {
                let (rx, ry) = self.buffer_pixel(x, y);
                let index = (ry - top) as usize * stride + (rx - left) as usize * 4;
                let raw = u32::from_ne_bytes(selected[index..index + 4].try_into()?);
                *pixel = unpack_shm_pixel(raw, format.format)?;
            }
            out.write_all(row.as_flattened())?;
        }

        Ok(())
    }
}

fn pixel_range(
    start: i32,
    length: i32,
    num: u32,
    den: i32,
    limit: u32,
) -> anyhow::Result<Range<u32>> {
    ensure!(
        length > 0 && den > 0 && num > 0,
        "invalid screenshot dimensions"
    );

    let start = i64::from(start);
    let end = start + i64::from(length);
    // Clip negative edges before scaling. u64 fits the product of two u32 values.
    let scale_edge = |edge: i64| edge.max(0) as u64 * u64::from(num);
    let first = (scale_edge(start) / den as u64).min(u64::from(limit)) as u32;
    let last = scale_edge(end).div_ceil(den as u64).min(u64::from(limit)) as u32;

    ensure!(
        first < last,
        "selected screenshot region is outside the monitor"
    );

    Ok(first..last)
}

#[cfg(test)]
mod tests {
    use super::*;
    use wayland_client::protocol::wl_shm;

    fn region(x: i32, y: i32, width: i32, height: i32) -> CustomRegion {
        CustomRegion {
            monitor: "TEST".into(),
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn fractional_edges_are_rounded_outward_and_clipped() {
        let size = Size {
            width: 10,
            height: 10,
        };

        let crop = Crop::new(&region(1, -1, 2, 3), Some((8, 8)), 1, size, 0).unwrap();
        assert_eq!(crop.x, 1..4);
        assert_eq!(crop.y, 0..3);
        assert!(Crop::new(&region(-3, 1, 2, 1), Some((8, 8)), 1, size, 0).is_err());

        let fallback = Crop::new(&region(1, 2, 1, 1), None, 2, size, 0).unwrap();
        assert_eq!((fallback.x, fallback.y), (2..4, 4..6));
    }

    #[test]
    fn all_transforms_produce_upright_rows_and_ignore_stride_padding() {
        let size = Size {
            width: 3,
            height: 2,
        };

        let format = ShmFormat {
            format: wl_shm::Format::Xrgb8888,
            size,
            stride: 16,
        };

        let mut file = tempfile::tempfile().unwrap();
        for value in [1u32, 2, 3, 0xff, 4, 5, 6, 0xff] {
            file.write_all(&(value << 16).to_ne_bytes()).unwrap();
        }

        for (transform, expected) in [
            [1, 2, 3, 4, 5, 6],
            [4, 1, 5, 2, 6, 3],
            [6, 5, 4, 3, 2, 1],
            [3, 6, 2, 5, 1, 4],
            [3, 2, 1, 6, 5, 4],
            [1, 4, 2, 5, 3, 6],
            [4, 5, 6, 1, 2, 3],
            [6, 3, 5, 2, 4, 1],
        ]
        .into_iter()
        .enumerate()
        {
            let crop = Crop::new(&region(0, 0, 3, 3), None, 1, size, transform as u32).unwrap();
            let mut pixels = Vec::new();
            crop.write_pixels(&file, format, &mut pixels).unwrap();

            let red: Vec<_> = pixels
                .as_chunks::<4>()
                .0
                .iter()
                .map(|rgba| rgba[0])
                .collect();
            assert_eq!(red, expected, "transform {transform}");

            let corner = Crop::new(&region(1, 1, 1, 1), None, 1, size, transform as u32).unwrap();
            pixels.clear();
            corner.write_pixels(&file, format, &mut pixels).unwrap();
            assert_eq!(
                pixels,
                [expected[crop.size().width as usize + 1], 0, 0, 255]
            );
        }
    }
}
