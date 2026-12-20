use crate::common::wayland_capture::{CaptureProbe, Size, fourcc};
use crate::config::BufferMode;
use pipewire::spa::{
    self,
    param::{
        ParamType,
        format::{FormatProperties, MediaSubtype, MediaType},
        video::VideoFormat,
    },
    pod::{self, Pod, deserialize::PodDeserializer, serialize::PodSerializer},
    sys as spa_sys,
};
use std::io;
use tracing::info;
use wayland_client::protocol::wl_shm;

#[derive(Debug, Clone)]
pub(super) struct StreamFormatState {
    pub(super) size: Size,
    offers: Vec<StreamFormatOffer>,
}

#[derive(Debug, Clone)]
struct StreamFormatOffer {
    spa_format: VideoFormat,
    modifiers: Vec<u64>,
}

impl StreamFormatState {
    pub(super) fn from_probe(probe: &CaptureProbe, mode: BufferMode) -> anyhow::Result<Self> {
        anyhow::ensure!(
            probe.size.width > 0
                && probe.size.height > 0
                && u64::from(probe.size.width) * u64::from(probe.size.height)
                    <= i32::MAX as u64 / 4,
            "invalid capture dimensions"
        );
        let allow_shm = mode != BufferMode::Dmabuf;
        let dmabuf_available = mode != BufferMode::Shm && probe.has_dmabuf_device;
        let mut offers = Vec::new();

        if dmabuf_available {
            for format in &probe.dmabuf_formats {
                let Some(spa_format) = drm_fourcc_to_spa(format.fourcc) else {
                    continue;
                };

                if format.modifiers.is_empty() {
                    continue;
                }

                offers.push(StreamFormatOffer {
                    spa_format,
                    modifiers: format.modifiers.clone(),
                });
            }
        }

        if allow_shm {
            for format in &probe.shm_formats {
                if let Some(spa_format) = shm_format_to_spa(format.format)
                    && !offers
                        .iter()
                        .any(|offer| offer.spa_format == spa_format && offer.modifiers.is_empty())
                {
                    offers.push(StreamFormatOffer {
                        spa_format,
                        modifiers: Vec::new(),
                    });
                }
            }
        }

        if offers.is_empty() {
            if !allow_shm && !probe.has_dmabuf_device {
                anyhow::bail!("no usable DMA-BUF device for screencast_buffer_mode = dmabuf");
            }
            anyhow::bail!(
                "no compatible PipeWire capture format (compositor advertised {} DMA-BUF and {} SHM formats, DMA-BUF usable: {dmabuf_available}, SHM allowed: {allow_shm})",
                probe.dmabuf_formats.len(),
                probe.shm_formats.len()
            );
        }

        Ok(Self {
            size: probe.size,
            offers,
        })
    }

    pub fn allows_shm(&self, format: VideoFormat) -> bool {
        self.offers
            .iter()
            .any(|offer| offer.spa_format == format && offer.modifiers.is_empty())
    }

    pub(super) fn format_params(&self, max_fps: u32) -> Vec<Vec<u8>> {
        self.offers
            .iter()
            .map(|offer| {
                format_param(
                    self.size,
                    offer.spa_format,
                    ModifierOffer::Choices(&offer.modifiers),
                    max_fps,
                )
            })
            .collect()
    }
}

pub(super) fn value_to_bytes(value: pod::Value) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut cursor = io::Cursor::new(&mut bytes);
    PodSerializer::serialize(&mut cursor, &value).expect("serialize pod value");
    bytes
}

pub(super) fn modifier_property(pod: &Pod) -> Option<pod::Property> {
    let (_, pod::Value::Object(object)) =
        PodDeserializer::deserialize_from::<pod::Value>(pod.as_bytes()).ok()?
    else {
        return None;
    };
    object
        .properties
        .into_iter()
        .find(|p| p.key == FormatProperties::VideoModifier.as_raw())
}

pub(super) fn modifier_choices(value: &pod::Value) -> Vec<u64> {
    match value {
        pod::Value::Long(m)
        | pod::Value::Choice(pod::ChoiceValue::Long(spa::utils::Choice(
            _,
            spa::utils::ChoiceEnum::None(m),
        ))) => vec![*m as u64],
        pod::Value::Choice(pod::ChoiceValue::Long(spa::utils::Choice(
            _,
            spa::utils::ChoiceEnum::Enum {
                default,
                alternatives,
            },
        ))) => std::iter::once(default)
            .chain(alternatives)
            .map(|v| *v as u64)
            .collect(),
        _ => vec![],
    }
}

pub(super) fn buffer_param(width: u32, height: u32, blocks: u32, use_dmabuf: bool) -> Vec<u8> {
    let dmabuf_bit = 1 << spa_sys::SPA_DATA_DmaBuf;
    let memfd_bit = 1 << spa_sys::SPA_DATA_MemFd;
    let data_type = if use_dmabuf { dmabuf_bit } else { memfd_bit };

    info!(
        "advertising pw buffer data type={} with {} blocks",
        data_type, blocks
    );

    let mut properties = vec![
        pod::Property {
            key: spa_sys::SPA_PARAM_BUFFERS_dataType,
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Choice(pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Flags {
                    default: data_type,
                    flags: vec![data_type],
                },
            ))),
        },
        pod::Property {
            key: spa_sys::SPA_PARAM_BUFFERS_align,
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Int(16),
        },
        pod::Property {
            key: spa_sys::SPA_PARAM_BUFFERS_blocks,
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Int(blocks as i32),
        },
        pod::Property {
            key: spa_sys::SPA_PARAM_BUFFERS_buffers,
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Choice(pod::ChoiceValue::Int(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: 4,
                    min: 1,
                    max: 32,
                },
            ))),
        },
    ];

    properties.extend([
        pod::Property {
            key: spa_sys::SPA_PARAM_BUFFERS_size,
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Int(if use_dmabuf {
                0
            } else {
                (width * height * 4) as i32
            }),
        },
        pod::Property {
            key: spa_sys::SPA_PARAM_BUFFERS_stride,
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Int(if use_dmabuf { 0 } else { width as i32 * 4 }),
        },
    ]);

    value_to_bytes(pod::Value::Object(pod::Object {
        type_: spa_sys::SPA_TYPE_OBJECT_ParamBuffers,
        id: spa_sys::SPA_PARAM_Buffers,
        properties,
    }))
}

pub(super) enum ModifierOffer<'a> {
    Choices(&'a [u64]),
    Fixed(u64),
}

pub(super) fn format_param(
    size: Size,
    video_format: VideoFormat,
    modifier: ModifierOffer<'_>,
    max_fps: u32,
) -> Vec<u8> {
    let Size { width, height } = size;
    let mut obj = spa::pod::object!(
        spa::utils::SpaTypes::ObjectParamFormat,
        ParamType::EnumFormat,
        spa::pod::property!(FormatProperties::MediaType, Id, MediaType::Video),
        spa::pod::property!(FormatProperties::MediaSubtype, Id, MediaSubtype::Raw),
        spa::pod::property!(
            FormatProperties::VideoSize,
            Rectangle,
            spa::utils::Rectangle { width, height }
        )
    );

    obj.properties.push(pod::Property {
        key: FormatProperties::VideoFramerate.as_raw(),
        flags: pod::PropertyFlags::empty(),
        value: pod::Value::Fraction(spa::utils::Fraction { num: 0, denom: 1 }),
    });

    if max_fps > 0 {
        obj.properties.push(pod::Property {
            key: FormatProperties::VideoMaxFramerate.as_raw(),
            flags: pod::PropertyFlags::empty(),
            value: pod::Value::Choice(pod::ChoiceValue::Fraction(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Range {
                    default: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                    min: spa::utils::Fraction { num: 1, denom: 1 },
                    max: spa::utils::Fraction {
                        num: max_fps,
                        denom: 1,
                    },
                },
            ))),
        });
    }

    obj.properties.push(pod::Property {
        key: FormatProperties::VideoFormat.as_raw(),
        flags: pod::PropertyFlags::empty(),
        value: pod::Value::Id(spa::utils::Id(video_format.as_raw())),
    });

    match modifier {
        ModifierOffer::Choices([]) => {}
        ModifierOffer::Fixed(modifier) => obj.properties.push(pod::Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: pod::PropertyFlags::MANDATORY,
            value: pod::Value::Long(modifier as i64),
        }),
        ModifierOffer::Choices(dmabuf_modifiers) => obj.properties.push(pod::Property {
            key: FormatProperties::VideoModifier.as_raw(),
            flags: pod::PropertyFlags::MANDATORY | pod::PropertyFlags::DONT_FIXATE,
            value: pod::Value::Choice(pod::ChoiceValue::Long(spa::utils::Choice(
                spa::utils::ChoiceFlags::empty(),
                spa::utils::ChoiceEnum::Enum {
                    default: dmabuf_modifiers[0] as i64,
                    alternatives: dmabuf_modifiers
                        .iter()
                        .map(|modifier| *modifier as i64)
                        .collect(),
                },
            ))),
        }),
    }

    value_to_bytes(pod::Value::Object(obj))
}

// FourCC and wl_shm disagree on the numeric values of ARGB8888 and XRGB8888.
const PIXEL_FORMATS: &[(u32, wl_shm::Format, VideoFormat)] = &[
    (fourcc(b"AR24"), wl_shm::Format::Argb8888, VideoFormat::BGRA),
    (fourcc(b"XR24"), wl_shm::Format::Xrgb8888, VideoFormat::BGRx),
    (fourcc(b"RA24"), wl_shm::Format::Rgba8888, VideoFormat::ABGR),
    (fourcc(b"RX24"), wl_shm::Format::Rgbx8888, VideoFormat::xBGR),
    (fourcc(b"AB24"), wl_shm::Format::Abgr8888, VideoFormat::RGBA),
    (fourcc(b"XB24"), wl_shm::Format::Xbgr8888, VideoFormat::RGBx),
    (fourcc(b"BA24"), wl_shm::Format::Bgra8888, VideoFormat::ARGB),
    (fourcc(b"BX24"), wl_shm::Format::Bgrx8888, VideoFormat::xRGB),
    (
        fourcc(b"XR30"),
        wl_shm::Format::Xrgb2101010,
        VideoFormat::xRGB_210LE,
    ),
    (
        fourcc(b"XB30"),
        wl_shm::Format::Xbgr2101010,
        VideoFormat::xBGR_210LE,
    ),
    (
        fourcc(b"AR30"),
        wl_shm::Format::Argb2101010,
        VideoFormat::ARGB_210LE,
    ),
    (
        fourcc(b"AB30"),
        wl_shm::Format::Abgr2101010,
        VideoFormat::ABGR_210LE,
    ),
];

fn drm_fourcc_to_spa(code: u32) -> Option<VideoFormat> {
    PIXEL_FORMATS.iter().find(|f| f.0 == code).map(|f| f.2)
}

pub(super) fn spa_to_drm_fourcc(format: VideoFormat) -> Option<u32> {
    PIXEL_FORMATS.iter().find(|f| f.2 == format).map(|f| f.0)
}

fn shm_format_to_spa(format: wl_shm::Format) -> Option<VideoFormat> {
    PIXEL_FORMATS.iter().find(|f| f.1 == format).map(|f| f.2)
}

pub(super) fn spa_to_shm_format(format: VideoFormat) -> Option<wl_shm::Format> {
    PIXEL_FORMATS.iter().find(|f| f.2 == format).map(|f| f.1)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::common::wayland_capture::{DmabufFormat, ShmFormat};

    #[test]
    fn fallback_only_offers_shared_memory_and_respects_dma_only_settings() {
        let size = Size {
            width: 64,
            height: 32,
        };
        let mut probe = CaptureProbe {
            size,
            has_dmabuf_device: true,
            shm_formats: vec![ShmFormat {
                size,
                stride: 256,
                format: wl_shm::Format::Xrgb8888,
            }],
            dmabuf_formats: vec![DmabufFormat {
                size,
                fourcc: fourcc(b"XR24"),
                modifiers: vec![0],
            }],
        };
        let initial = StreamFormatState::from_probe(&probe, BufferMode::Auto).unwrap();
        let offers = initial.format_params(30);
        assert_eq!(offers.len(), 2);
        assert!(modifier_property(Pod::from_bytes(&offers[0]).unwrap()).is_some());
        assert!(modifier_property(Pod::from_bytes(&offers[1]).unwrap()).is_none());
        let fallback = StreamFormatState::from_probe(&probe, BufferMode::Shm).unwrap();
        assert_eq!(fallback.format_params(30), offers[1..]);
        assert!(
            !StreamFormatState::from_probe(&probe, BufferMode::Dmabuf)
                .unwrap()
                .allows_shm(VideoFormat::BGRx)
        );
        probe.has_dmabuf_device = false;
        assert!(StreamFormatState::from_probe(&probe, BufferMode::Dmabuf).is_err());
        assert_eq!(
            StreamFormatState::from_probe(&probe, BufferMode::Auto)
                .unwrap()
                .format_params(30),
            offers[1..]
        );
        probe.has_dmabuf_device = true;
        probe.shm_formats.clear();
        assert!(StreamFormatState::from_probe(&probe, BufferMode::Shm).is_err());
    }
}
