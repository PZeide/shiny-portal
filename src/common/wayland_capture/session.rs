use super::*;
use crate::config::BufferMode;
use rustix::event::{PollFd, PollFlags, poll};
use std::{os::unix::net::UnixStream, time::Instant};

/// Wait for Wayland, the PipeWire loop, cancellation, or the next scheduler deadline.
pub fn wait_for_events(
    conn: &Connection,
    stop: &UnixStream,
    pipewire: Option<BorrowedFd<'_>>,
    deadline: Option<Instant>,
) -> anyhow::Result<()> {
    let Some(reader) = conn.prepare_read() else {
        return Ok(());
    };

    let mut events = PollFlags::IN;
    match conn.flush() {
        Ok(()) => {}
        Err(wayland_client::backend::WaylandError::Io(e))
            if e.kind() == std::io::ErrorKind::WouldBlock =>
        {
            events |= PollFlags::OUT
        }
        Err(e) => return Err(e.into()),
    }

    let mut fds = vec![PollFd::new(conn, events), PollFd::new(stop, PollFlags::IN)];
    if let Some(fd) = pipewire {
        fds.push(PollFd::from_borrowed_fd(fd, PollFlags::IN));
    }

    let timeout = deadline
        .map(|t| t.saturating_duration_since(Instant::now()).try_into())
        .transpose()?;

    match poll(&mut fds, timeout.as_ref()) {
        Err(rustix::io::Errno::INTR) => return Ok(()),
        result => result?,
    };

    anyhow::ensure!(fds[1].revents().is_empty(), "capture stopped");

    if fds[0]
        .revents()
        .intersects(PollFlags::IN | PollFlags::ERR | PollFlags::HUP)
    {
        match reader.read() {
            Ok(_) => {}
            Err(wayland_client::backend::WaylandError::Io(e))
                if e.kind() == std::io::ErrorKind::WouldBlock => {}
            Err(err) => return Err(err.into()),
        }
    }
    Ok(())
}

pub(super) fn wait_until(
    conn: &Connection,
    stop: &UnixStream,
    deadline: Instant,
) -> anyhow::Result<()> {
    anyhow::ensure!(Instant::now() < deadline, "timed out waiting for Wayland");
    wait_for_events(conn, stop, None, Some(deadline))
}

pub struct CapturedFrame {
    pub pts: i64,
    pub transform: u32,
    pub damage: Vec<DamageRect>,
}

pub struct CaptureSession {
    capture: DirectCapture,
    session: ExtImageCopyCaptureSessionV1,
    queue: EventQueue<CaptureState>,
    state: CaptureState,
    shm: Option<WlShm>,
    pub probe: CaptureProbe,
    stop: UnixStream,
}

impl CaptureSession {
    pub fn open(
        mut capture: DirectCapture,
        target: &CaptureTarget,
        cursor: bool,
        buffer_mode: BufferMode,
        stop: UnixStream,
        deadline: Instant,
    ) -> anyhow::Result<Self> {
        let mut queue = capture.conn.new_event_queue();
        let session = capture.open_session(target, cursor, &queue.handle())?;
        let mut state = CaptureState::new(buffer_mode != BufferMode::Shm);

        let probe = loop {
            queue.dispatch_pending(&mut state)?;
            anyhow::ensure!(!state.stopped, "capture source disappeared");
            if let Some((probe, device)) = state.completed.take() {
                capture.gbm = device;
                break probe;
            }

            wait_until(&capture.conn, &stop, deadline)?;
        };

        let shm = capture
            .globals
            .bind::<WlShm, _, _>(&queue.handle(), 1..=1, ())
            .ok();
        Ok(Self {
            capture,
            session,
            queue,
            state,
            shm,
            probe,
            stop,
        })
    }

    pub fn connection(&self) -> &Connection {
        &self.capture.conn
    }

    pub fn dispatch(&mut self) -> anyhow::Result<bool> {
        self.capture
            .output_queue
            .dispatch_pending(&mut self.capture.discovery)?;

        self.queue.dispatch_pending(&mut self.state)?;
        anyhow::ensure!(!self.state.stopped, "capture source disappeared");

        if let Some((probe, device)) = self.state.completed.take() {
            self.probe = probe;
            self.capture.gbm = device;
            return Ok(true);
        }

        Ok(false)
    }

    pub fn output(&self, handle: &WlOutput) -> Option<&OutputInfo> {
        self.capture
            .outputs()
            .iter()
            .find(|output| &output.output == handle)
    }

    pub fn wait(&self, deadline: Instant) -> anyhow::Result<()> {
        wait_until(&self.capture.conn, &self.stop, deadline)
    }

    pub fn request(&mut self, buffer: &DirectCaptureBuffer, damage: &DamageSet) {
        debug_assert!(self.state.active_frame.is_none());

        let frame = self.session.create_frame(&self.queue.handle(), ());
        frame.attach_buffer(buffer.wl_buffer());

        for rect in damage.rects_for_frame(buffer.size()) {
            frame.damage_buffer(rect.x, rect.y, rect.width, rect.height);
        }

        frame.capture();
        self.state.active_frame = Some(frame);
    }

    pub fn completion(&mut self) -> Option<Result<CapturedFrame, CaptureError>> {
        let status = self.state.frame_state.take()?;
        let metadata = CapturedFrame {
            pts: self.state.pts,
            transform: self.state.transform,
            damage: std::mem::take(&mut self.state.damage_rects),
        };

        self.cancel_frame();

        Some(match status {
            FrameState::Ready => Ok(metadata),
            FrameState::Failed(WEnum::Value(FailureReason::BufferConstraints)) => {
                Err(CaptureError::BufferConstraints)
            }
            FrameState::Failed(_) => Err(CaptureError::Failed),
        })
    }

    pub fn cancel_frame(&mut self) {
        if let Some(frame) = self.state.active_frame.take() {
            frame.destroy();
        }

        self.state.frame_state = None;
        self.state.damage_rects.clear();
    }

    /// Ask GBM to choose from the compositor/consumer modifier intersection.
    pub fn test_dma(&self, fourcc: u32, choices: &[u64]) -> anyhow::Result<(u64, u32)> {
        let device = self
            .capture
            .gbm
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing GBM device"))?;

        let format = gbm::Format::try_from(fourcc)?;
        let Size { width, height } = self.probe.size;
        let supported = |m: &u64| {
            self.probe
                .dmabuf_formats
                .iter()
                .any(|f| f.fourcc == fourcc && f.modifiers.contains(m))
        };

        let candidates: Vec<_> = choices
            .iter()
            .copied()
            .filter(supported)
            .filter(|m| *m != DRM_FORMAT_MOD_INVALID)
            .map(Modifier::from)
            .collect();

        if !candidates.is_empty()
            && let Ok(bo) = device.create_buffer_object_with_modifiers2::<()>(
                width,
                height,
                format,
                candidates.iter().copied(),
                BufferObjectFlags::RENDERING,
            )
            && candidates.contains(&bo.modifier())
        {
            return Ok((bo.modifier().into(), bo.plane_count()));
        }

        anyhow::ensure!(
            choices.contains(&DRM_FORMAT_MOD_INVALID) && supported(&DRM_FORMAT_MOD_INVALID),
            "no allocatable modifier for {format:?}"
        );

        let bo = device.create_buffer_object::<()>(
            width,
            height,
            format,
            BufferObjectFlags::RENDERING,
        )?;

        Ok((DRM_FORMAT_MOD_INVALID, bo.plane_count()))
    }

    pub fn allocate_dma(&self, fourcc: u32, modifier: u64) -> anyhow::Result<DirectCaptureBuffer> {
        let format = self
            .probe
            .dmabuf_formats
            .iter()
            .find(|fmt| fmt.fourcc == fourcc && fmt.modifiers.contains(&modifier))
            .ok_or_else(|| anyhow::anyhow!("unsupported DMA-BUF format or modifier"))?;

        let device = self
            .capture
            .gbm
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("missing GBM device"))?;

        self.capture
            .create_dmabuf_buffer_for_format(device, &self.stop, format.clone(), modifier)
    }

    pub fn allocate_shm(
        &self,
        format: wl_shm::Format,
        fd: BorrowedFd<'_>,
    ) -> anyhow::Result<DirectCaptureBuffer> {
        let format = self
            .probe
            .shm_formats
            .iter()
            .find(|fmt| fmt.format == format)
            .ok_or_else(|| anyhow::anyhow!("unsupported SHM format"))?;

        let shm = self
            .shm
            .as_ref()
            .ok_or_else(|| anyhow::anyhow!("wl_shm is unavailable"))?;

        DirectCapture::allocate_shm(shm, &self.queue.handle(), *format, fd)
    }
}

impl Drop for CaptureSession {
    fn drop(&mut self) {
        self.cancel_frame();
        self.session.destroy();
    }
}

// Discovery uses Wayland roundtrips. Shutdown wakes a blocked roundtrip on timeout or cancellation.
struct DiscoverySocket(Option<UnixStream>);

impl Drop for DiscoverySocket {
    fn drop(&mut self) {
        if let Some(socket) = &self.0 {
            let _ = socket.shutdown(std::net::Shutdown::Both);
        }
    }
}

impl DirectCapture {
    pub async fn connect() -> anyhow::Result<Self> {
        let conn = Connection::connect_to_env()?;
        let mut guard = DiscoverySocket(Some(conn.as_fd().try_clone_to_owned()?.into()));
        let discovery = tokio::task::spawn_blocking(move || Self::discover(conn));
        let result = tokio::time::timeout(std::time::Duration::from_secs(5), discovery).await??;
        guard.0.take();
        result
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn idle_wayland_wait_wakes_when_the_controller_drops() {
        let (client, _unused_compositor) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(client).unwrap();
        let (control, worker) = UnixStream::pair().unwrap();
        drop(control);
        let result = wait_for_events(
            &conn,
            &worker,
            None,
            Some(Instant::now() + std::time::Duration::from_secs(1)),
        );

        assert_eq!(result.unwrap_err().to_string(), "capture stopped");
    }
}
