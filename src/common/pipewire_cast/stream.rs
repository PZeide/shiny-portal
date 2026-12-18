use super::{
    buffers::StreamBuffer,
    formats::{
        ModifierOffer, StreamFormatState, buffer_param, format_param, modifier_choices,
        modifier_property, spa_to_drm_fourcc,
    },
    metadata,
};
use crate::{
    common::wayland_capture::{CaptureError, CaptureSession, CapturedFrame, DamageSet},
    config::Config,
};
use pipewire::{
    self as pw,
    spa::{
        param::video::{VideoFormat, VideoInfoRaw},
        pod::{self, Pod},
    },
};
use std::{
    collections::HashMap,
    time::{Duration, Instant},
};
use tracing::warn;

type Buffer = *mut pw::sys::pw_buffer;

pub(super) struct CastStream {
    session: CaptureSession,
    config: Config,
    formats: StreamFormatState,
    selected: Option<(VideoFormat, Option<u64>)>,
    buffers: HashMap<Buffer, StreamBuffer>,
    pending: Option<Buffer>,
    next_frame: Instant,
    sequence: u64,
    shm_only: bool,
    allocation_error: Option<anyhow::Error>,
    pub playing: bool,
    pub buffer_available: bool,
    full_damage: bool,
}

impl CastStream {
    pub fn new(session: CaptureSession, config: Config) -> anyhow::Result<Self> {
        let formats =
            StreamFormatState::from_probe(&session.probe, true, config.allow_screencast_shm)?;
        Ok(Self {
            session,
            config,
            formats,
            selected: None,
            buffers: HashMap::new(),
            pending: None,
            next_frame: Instant::now(),
            sequence: 0,
            shm_only: false,
            allocation_error: None,
            playing: false,
            buffer_available: false,
            full_damage: true,
        })
    }

    pub fn format_params(&self) -> Vec<Vec<u8>> {
        self.formats.format_params(self.config.max_fps)
    }

    fn refresh(&mut self) -> anyhow::Result<Vec<Vec<u8>>> {
        self.formats = StreamFormatState::from_probe(
            &self.session.probe,
            !self.shm_only,
            self.config.allow_screencast_shm,
        )?;

        self.allocation_error = None;
        self.selected = None;
        self.full_damage = true;
        Ok(self.format_params())
    }

    fn fallback(&mut self, error: anyhow::Error) -> anyhow::Result<Vec<Vec<u8>>> {
        if self.shm_only
            || !self.config.allow_screencast_shm
            || self.session.probe.shm_formats.is_empty()
        {
            return Err(error);
        }

        warn!("DMA-BUF negotiation failed, switching to SHM: {error}");
        self.shm_only = true;
        self.refresh()
    }

    pub fn add_buffer(&mut self, ptr: Buffer) {
        if self.allocation_error.is_some() {
            return;
        }

        let Some((format, modifier)) = self.selected else {
            return;
        };

        match unsafe { StreamBuffer::allocate(ptr, &self.session, format, modifier) } {
            Ok(buffer) => {
                self.buffers.insert(ptr, buffer);
                self.buffer_available = true;
            }
            Err(error) => self.allocation_error = Some(error),
        }
    }

    pub fn remove_buffer(&mut self, ptr: Buffer) {
        if self.pending == Some(ptr) {
            self.session.cancel_frame();
            self.pending = None;
            self.reset_damage();
        }

        self.buffers.remove(&ptr);
    }

    fn reset_damage(&mut self) {
        self.full_damage = true;
        for buffer in self.buffers.values_mut() {
            buffer.damage = DamageSet::full();
        }
    }

    fn cancel(&mut self, stream: &pw::stream::Stream) {
        if let Some(ptr) = self.pending.take() {
            self.session.cancel_frame();
            unsafe {
                pw::sys::pw_stream_return_buffer(stream.as_raw_ptr(), ptr);
            }

            self.reset_damage();
        }
    }

    pub fn capture_deadline(&self, now: Instant) -> Option<Instant> {
        (self.playing
            && self.buffer_available
            && self.pending.is_none()
            && self.selected.is_some()
            && self.next_frame > now)
            .then_some(self.next_frame)
    }

    pub fn advance(
        &mut self,
        stream: &pw::stream::Stream,
        now: Instant,
    ) -> anyhow::Result<Option<Vec<Vec<u8>>>> {
        if self.session.dispatch()? {
            self.cancel(stream);
            self.reset_damage();
            return self.refresh().map(Some);
        }

        if let Some(err) = self.allocation_error.take() {
            self.cancel(stream);
            if self.selected.is_some_and(|(_, m)| m.is_some()) {
                return self.fallback(err).map(Some);
            }
            return Err(err);
        }

        if !self.playing {
            self.cancel(stream);
            return Ok(None);
        }

        if let Some(frame) = self.session.completion()
            && let Some(ptr) = self.pending.take()
        {
            match frame {
                Ok(frame) => self.publish(stream, ptr, frame),
                Err(err) => {
                    unsafe {
                        pw::sys::pw_stream_return_buffer(stream.as_raw_ptr(), ptr);
                    }
                    self.reset_damage();
                    if matches!(err, CaptureError::BufferConstraints) {
                        return self.refresh().map(Some);
                    }
                    return Err(err.into());
                }
            }
        }

        self.request_frame(stream, now);
        Ok(None)
    }

    fn publish(&mut self, stream: &pw::stream::Stream, ptr: Buffer, mut frame: CapturedFrame) {
        if std::mem::take(&mut self.full_damage) {
            frame.damage = DamageSet::full().rects_for_frame(self.formats.size);
        }

        unsafe {
            metadata::write(ptr, &frame, self.formats.size, self.sequence);
        }

        self.sequence = self.sequence.wrapping_add(1);
        for (other, buf) in &mut self.buffers {
            if *other == ptr {
                buf.damage = DamageSet::empty();
            } else {
                buf.damage.add_many(&frame.damage, self.formats.size);
            }
        }

        unsafe {
            stream.queue_raw_buffer(ptr);
        }
    }

    fn request_frame(&mut self, stream: &pw::stream::Stream, now: Instant) {
        if self.pending.is_some()
            || self.selected.is_none()
            || !self.buffer_available
            || now < self.next_frame
        {
            return;
        }

        let ptr = unsafe { stream.dequeue_raw_buffer() };
        if ptr.is_null() {
            self.buffer_available = false;
            return;
        }

        let Some(buffer) = self.buffers.get(&ptr).filter(|buf| {
            buf.capture.size() == self.formats.size && self.selected == Some(buf.format)
        }) else {
            unsafe {
                pw::sys::pw_stream_return_buffer(stream.as_raw_ptr(), ptr);
            }
            self.buffer_available = false;
            return;
        };

        self.session.request(&buffer.capture, &buffer.damage);
        self.pending = Some(ptr);
        if self.config.max_fps > 0 {
            self.next_frame =
                Instant::now() + Duration::from_secs_f64(1.0 / f64::from(self.config.max_fps));
        }
    }

    pub fn set_format(
        &mut self,
        stream: &pw::stream::Stream,
        pod: Option<&Pod>,
    ) -> anyhow::Result<Option<Vec<Vec<u8>>>> {
        self.cancel(stream);
        self.selected = None;
        self.reset_damage();
        pod.map(|pod| self.negotiate(pod)).transpose()
    }

    fn negotiate(&mut self, pod: &Pod) -> anyhow::Result<Vec<Vec<u8>>> {
        let mut info = VideoInfoRaw::new();
        info.parse(pod)?;
        let format = info.format();
        let size = self.formats.size;
        anyhow::ensure!(
            info.size().width == size.width && info.size().height == size.height,
            "negotiated size does not match capture constraints"
        );

        let property = modifier_property(pod);
        let mut modifier = None;
        let mut planes = 1;

        if let Some(property) = property {
            anyhow::ensure!(!self.shm_only, "consumer rejected shared memory fallback");
            let fourcc = spa_to_drm_fourcc(format)
                .ok_or_else(|| anyhow::anyhow!("unsupported DMA-BUF format"))?;

            let (chosen, plane_count) = match self
                .session
                .test_dma(fourcc, &modifier_choices(&property.value))
            {
                Ok(allocation) => allocation,
                Err(err) => return self.fallback(err),
            };

            if property.flags.contains(pod::PropertyFlags::DONT_FIXATE) {
                let mut params = vec![format_param(
                    size,
                    format,
                    ModifierOffer::Fixed(chosen),
                    self.config.max_fps,
                )];
                params.extend(self.format_params());
                return Ok(params);
            }

            modifier = Some(chosen);
            planes = plane_count;
        } else {
            anyhow::ensure!(
                self.formats.allows_shm(format),
                "consumer selected an unavailable SHM format"
            );
        }

        self.selected = Some((format, modifier));
        let mut params = vec![buffer_param(
            size.width,
            size.height,
            planes,
            modifier.is_some(),
        )];

        params.extend(metadata::parameters());
        Ok(params)
    }
}
