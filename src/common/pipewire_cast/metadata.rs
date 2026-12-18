use super::formats::value_to_bytes;
use crate::common::wayland_capture::{CapturedFrame, Size};
use pipewire::{
    self as pw,
    spa::{self, pod, sys as spa_sys},
};

const REGION_COUNT: usize = 16;

pub(super) fn parameters() -> Vec<Vec<u8>> {
    use spa_sys::*;
    [
        (SPA_META_Header, size_of::<spa_meta_header>()),
        (
            SPA_META_VideoTransform,
            size_of::<spa_meta_videotransform>(),
        ),
        (
            SPA_META_VideoDamage,
            REGION_COUNT * size_of::<spa_meta_region>(),
        ),
    ]
    .into_iter()
    .map(|(kind, size)| {
        value_to_bytes(pod::Value::Object(pod::Object {
            type_: SPA_TYPE_OBJECT_ParamMeta,
            id: SPA_PARAM_Meta,
            properties: vec![
                pod::Property::new(SPA_PARAM_META_type, pod::Value::Id(spa::utils::Id(kind))),
                pod::Property::new(SPA_PARAM_META_size, pod::Value::Int(size as i32)),
            ],
        }))
    })
    .collect()
}

/// Writes only metadata blocks actually negotiated on this dequeued buffer.
pub(super) unsafe fn write(
    ptr: *mut pw::sys::pw_buffer,
    frame: &CapturedFrame,
    size: Size,
    sequence: u64,
) {
    use spa_sys::*;
    let buf = unsafe { (*ptr).buffer };

    unsafe {
        let header = spa_buffer_find_meta_data(buf, SPA_META_Header, size_of::<spa_meta_header>())
            .cast::<spa_meta_header>();

        if let Some(h) = header.as_mut() {
            h.flags = 0;
            h.offset = 0;
            h.pts = frame.pts;
            h.dts_offset = 0;
            h.seq = sequence;
        }

        let transform = spa_buffer_find_meta_data(
            buf,
            SPA_META_VideoTransform,
            size_of::<spa_meta_videotransform>(),
        )
        .cast::<spa_meta_videotransform>();

        if let Some(t) = transform.as_mut() {
            t.transform = frame.transform;
        }

        if let Some(meta) = spa_buffer_find_meta(buf, SPA_META_VideoDamage).as_ref() {
            let capacity = meta.size as usize / size_of::<spa_meta_region>();
            if capacity == 0 || meta.data.is_null() {
                return;
            }

            let regions =
                std::slice::from_raw_parts_mut(meta.data.cast::<spa_meta_region>(), capacity);

            regions.fill(spa_meta_region {
                region: spa_region {
                    position: spa_point { x: 0, y: 0 },
                    size: spa_rectangle {
                        width: 0,
                        height: 0,
                    },
                },
            });

            if frame.damage.len() > capacity {
                regions[0].region.size = spa_rectangle {
                    width: size.width,
                    height: size.height,
                };
            } else {
                for (entry, rect) in regions.iter_mut().zip(&frame.damage) {
                    entry.region = spa_region {
                        position: spa_point {
                            x: rect.x,
                            y: rect.y,
                        },
                        size: spa_rectangle {
                            width: rect.width as u32,
                            height: rect.height as u32,
                        },
                    };
                }
            }
        }
    }
}
