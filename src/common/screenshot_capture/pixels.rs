use crate::common::wayland_capture::ShmFormat;
use wayland_client::protocol::wl_shm;

pub(super) fn choose_readable_shm_format(formats: &[ShmFormat]) -> Option<ShmFormat> {
    const PREFERRED: &[wl_shm::Format] = &[
        wl_shm::Format::Argb8888,
        wl_shm::Format::Xrgb8888,
        wl_shm::Format::Abgr8888,
        wl_shm::Format::Xbgr8888,
        wl_shm::Format::Argb2101010,
        wl_shm::Format::Xrgb2101010,
        wl_shm::Format::Abgr2101010,
        wl_shm::Format::Xbgr2101010,
    ];

    PREFERRED.iter().find_map(|candidate| {
        formats
            .iter()
            .find(|format| format.format == *candidate)
            .copied()
    })
}

pub(super) fn unpack_shm_pixel(pixel: u32, format: wl_shm::Format) -> anyhow::Result<[u8; 4]> {
    let result = match format {
        wl_shm::Format::Argb8888 => [
            (pixel >> 16) as u8,
            (pixel >> 8) as u8,
            pixel as u8,
            (pixel >> 24) as u8,
        ],
        wl_shm::Format::Xrgb8888 => [(pixel >> 16) as u8, (pixel >> 8) as u8, pixel as u8, 255],
        wl_shm::Format::Abgr8888 => [
            pixel as u8,
            (pixel >> 8) as u8,
            (pixel >> 16) as u8,
            (pixel >> 24) as u8,
        ],
        wl_shm::Format::Xbgr8888 => [pixel as u8, (pixel >> 8) as u8, (pixel >> 16) as u8, 255],
        wl_shm::Format::Argb2101010 => [
            ten_to_eight((pixel >> 20) & 0x3ff),
            ten_to_eight((pixel >> 10) & 0x3ff),
            ten_to_eight(pixel & 0x3ff),
            two_to_eight(pixel >> 30),
        ],
        wl_shm::Format::Xrgb2101010 => [
            ten_to_eight((pixel >> 20) & 0x3ff),
            ten_to_eight((pixel >> 10) & 0x3ff),
            ten_to_eight(pixel & 0x3ff),
            255,
        ],
        wl_shm::Format::Abgr2101010 => [
            ten_to_eight(pixel & 0x3ff),
            ten_to_eight((pixel >> 10) & 0x3ff),
            ten_to_eight((pixel >> 20) & 0x3ff),
            two_to_eight(pixel >> 30),
        ],
        wl_shm::Format::Xbgr2101010 => [
            ten_to_eight(pixel & 0x3ff),
            ten_to_eight((pixel >> 10) & 0x3ff),
            ten_to_eight((pixel >> 20) & 0x3ff),
            255,
        ],
        _ => anyhow::bail!("unsupported screenshot shm format {format:?}"),
    };
    Ok(result)
}

fn ten_to_eight(value: u32) -> u8 {
    ((value * 255 + 511) / 1023) as u8
}

fn two_to_eight(value: u32) -> u8 {
    ((value & 0x3) * 85) as u8
}
