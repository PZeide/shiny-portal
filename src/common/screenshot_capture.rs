mod crop;
mod output;
mod pixels;

use std::{
    fs::File,
    os::{fd::AsFd, unix::net::UnixStream},
    time::{Duration, Instant},
};

use crate::common::{
    shell_ipc::CustomRegion,
    wayland_capture::{
        CaptureError, CaptureSession, CaptureTarget, DamageSet, DirectCapture, ShmFormat,
    },
};
use crate::config::BufferMode;
use anyhow::Context;
use crop::Crop;
use output::PendingScreenshot;
use pixels::choose_readable_shm_format;
use rustix::fs::{MemfdFlags, SealFlags, fcntl_add_seals, ftruncate, memfd_create};

const CAPTURE_TIMEOUT: Duration = Duration::from_secs(5);

pub async fn capture_region(
    region: CustomRegion,
    compression: png::Compression,
) -> anyhow::Result<String> {
    let deadline = Instant::now() + CAPTURE_TIMEOUT;
    let capture = DirectCapture::connect()
        .await
        .context("Wayland discovery failed")?;
    let (control, stop) = UnixStream::pair()?;
    let worker = tokio::task::spawn_blocking(move || {
        let output = capture
            .outputs()
            .iter()
            .find(|o| o.name == region.monitor)
            .context("selected monitor disappeared")?
            .output
            .clone();

        let target = CaptureTarget::Output(output.clone());
        let mut session =
            CaptureSession::open(capture, &target, false, BufferMode::Shm, stop, deadline)?;
        let (file, format, transform) = capture_frame(&mut session, deadline)?;
        let geometry = session
            .output(&output)
            .context("selected monitor disappeared")?;

        let crop = Crop::new(
            &region,
            geometry.logical_size,
            geometry.scale,
            format.size,
            transform,
        )?;
        anyhow::Ok((file, format, crop))
    });

    // Closing the controller on timeout or Request.Close wakes the Wayland worker.
    let (file, format, crop) = tokio::time::timeout_at(deadline.into(), worker).await???;
    drop(control);

    let png = tokio::task::spawn_blocking(move || {
        PendingScreenshot::encode(&file, format, &crop, compression)
    })
    .await??;

    png.publish()
}

fn capture_frame(
    session: &mut CaptureSession,
    deadline: Instant,
) -> anyhow::Result<(File, ShmFormat, u32)> {
    for _ in 0..2 {
        let format = choose_readable_shm_format(&session.probe.shm_formats)
            .context("compositor offered no readable screenshot format")?;
        anyhow::ensure!(
            format.size.width > 0
                && format.size.height > 0
                && u64::from(format.stride) >= u64::from(format.size.width) * 4
                && format.byte_size() <= i32::MAX as u64,
            "invalid screenshot buffer dimensions"
        );

        let fd = memfd_create(
            c"shiny-screenshot",
            MemfdFlags::CLOEXEC | MemfdFlags::ALLOW_SEALING,
        )?;

        ftruncate(&fd, format.byte_size())?;
        fcntl_add_seals(&fd, SealFlags::GROW | SealFlags::SHRINK | SealFlags::SEAL)?;

        let buffer = session.allocate_shm(format.format, fd.as_fd())?;
        session.request(&buffer, &DamageSet::full());

        loop {
            if session.dispatch()? {
                session.cancel_frame();
                break;
            }

            match session.completion() {
                Some(Ok(frame)) => return Ok((fd.into(), format, frame.transform)),
                Some(Err(CaptureError::BufferConstraints)) => break,
                Some(Err(err)) => return Err(err.into()),
                None => session.wait(deadline)?,
            }
        }
    }
    anyhow::bail!("capture constraints changed again during the screenshot")
}
