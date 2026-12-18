use super::formats::{spa_to_drm_fourcc, spa_to_shm_format};
use crate::common::wayland_capture::{CaptureSession, DamageSet, DirectCaptureBuffer};
use pipewire::{
    self as pw,
    spa::{param::video::VideoFormat, sys as spa_sys},
};
use std::os::fd::{AsFd, AsRawFd, OwnedFd};

pub(super) struct StreamBuffer {
    pub capture: DirectCaptureBuffer,
    pub damage: DamageSet,
    pub format: (VideoFormat, Option<u64>),
    // PipeWire borrows these descriptors until it removes the buffer.
    _fds: Vec<OwnedFd>,
}

impl StreamBuffer {
    /// The stream owns the SPA data array for the duration of add_buffer.
    pub unsafe fn allocate(
        ptr: *mut pw::sys::pw_buffer,
        session: &CaptureSession,
        format: VideoFormat,
        modifier: Option<u64>,
    ) -> anyhow::Result<Self> {
        let buffer = unsafe { &mut *(*ptr).buffer };
        anyhow::ensure!(
            buffer.n_datas > 0 && !buffer.datas.is_null(),
            "missing SPA data blocks"
        );

        let datas =
            unsafe { std::slice::from_raw_parts_mut(buffer.datas, buffer.n_datas as usize) };

        let kind = if modifier.is_some() {
            spa_sys::SPA_DATA_DmaBuf
        } else {
            spa_sys::SPA_DATA_MemFd
        };

        anyhow::ensure!(
            datas
                .iter()
                .all(|d| !d.chunk.is_null() && d.type_ & (1 << kind) != 0),
            "unexpected SPA buffer layout"
        );

        let size = session.probe.size;
        let (capture, planes) = if let Some(modifier) = modifier {
            let fourcc = spa_to_drm_fourcc(format)
                .ok_or_else(|| anyhow::anyhow!("unsupported DMA-BUF format"))?;
            let capture = session.allocate_dma(fourcc, modifier)?;
            let bo = capture.dmabuf_bo().expect("DMA allocation");

            anyhow::ensure!(
                bo.plane_count() as usize == datas.len(),
                "DMA-BUF plane count changed"
            );

            let mut planes = Vec::new();
            for i in 0..bo.plane_count() as i32 {
                let fd = bo.fd_for_plane(i)?;
                let length = u32::try_from(rustix::fs::seek(&fd, rustix::fs::SeekFrom::End(0))?)?;
                let offset = bo.offset(i);
                anyhow::ensure!(offset < length, "invalid DMA-BUF plane offset");
                planes.push((fd, offset, bo.stride_for_plane(i), length));
            }

            (capture, planes)
        } else {
            anyhow::ensure!(datas.len() == 1, "expected one SHM plane");
            let format = spa_to_shm_format(format)
                .ok_or_else(|| anyhow::anyhow!("unsupported SHM format"))?;

            let fd = rustix::fs::memfd_create(
                c"shiny-screencast",
                rustix::fs::MemfdFlags::CLOEXEC | rustix::fs::MemfdFlags::ALLOW_SEALING,
            )?;

            let stride = size.width * 4;
            rustix::fs::ftruncate(&fd, u64::from(stride) * u64::from(size.height))?;
            use rustix::fs::SealFlags;
            rustix::fs::fcntl_add_seals(
                &fd,
                SealFlags::SHRINK | SealFlags::GROW | SealFlags::SEAL,
            )?;

            (
                session.allocate_shm(format, fd.as_fd())?,
                vec![(fd, 0, stride, size.height * stride)],
            )
        };

        let mut fds = Vec::new();
        for (data, (fd, offset, stride, length)) in datas.iter_mut().zip(planes) {
            data.type_ = kind;
            data.flags = spa_sys::SPA_DATA_FLAG_READABLE;
            data.fd = i64::from(fd.as_raw_fd());
            data.mapoffset = 0;
            data.data = std::ptr::null_mut();
            data.maxsize = length;

            unsafe {
                (*data.chunk).offset = offset;
                (*data.chunk).stride = stride as i32;
                (*data.chunk).size = length - offset;
                (*data.chunk).flags = 0;
            }

            fds.push(fd);
        }

        Ok(Self {
            capture,
            damage: DamageSet::full(),
            _fds: fds,
            format: (format, modifier),
        })
    }
}
