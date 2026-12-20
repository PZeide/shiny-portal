use std::{
    fs::{File, Permissions},
    os::unix::{ffi::OsStrExt, fs::PermissionsExt},
    path::{Path, PathBuf},
};

use super::crop::Crop;
use crate::common::wayland_capture::ShmFormat;
use tempfile::{Builder, NamedTempFile, TempDir};

/// Keeps both the staging file and its private directory scoped to the pending request.
pub(super) struct PendingScreenshot {
    file: NamedTempFile,
    directory: TempDir,
}

impl PendingScreenshot {
    pub fn encode(
        source: &File,
        format: ShmFormat,
        crop: &Crop,
        compression: png::Compression,
    ) -> anyhow::Result<Self> {
        let parent = std::env::var_os("XDG_RUNTIME_DIR")
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(std::env::temp_dir);

        let directory = Builder::new()
            .prefix("shiny-screenshot-")
            .permissions(Permissions::from_mode(0o700))
            .tempdir_in(parent)?;

        let mut file = NamedTempFile::new_in(directory.path())?;
        let size = crop.size();
        let mut encoder = png::Encoder::new(file.as_file_mut(), size.width, size.height);
        encoder.set_compression(compression);
        encoder.set_color(png::ColorType::Rgba);
        encoder.set_depth(png::BitDepth::Eight);

        let mut writer = encoder.write_header()?;
        {
            let mut rows = writer.stream_writer()?;
            crop.write_pixels(source, format, &mut rows)?;
            rows.finish()?;
        }

        writer.finish()?;
        Ok(Self { file, directory })
    }

    pub fn publish(self) -> anyhow::Result<String> {
        let path = self.directory.path().join("screenshot.png");
        self.file.persist_noclobber(&path)?;
        let _ = self.directory.keep();

        Ok(path_to_file_uri(&path))
    }
}

fn path_to_file_uri(path: &Path) -> String {
    let mut uri = String::from("file://");
    for byte in path.as_os_str().as_bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                uri.push(*byte as char)
            }
            _ => {
                use std::fmt::Write;
                write!(uri, "%{byte:02X}").expect("writing failed");
            }
        }
    }

    uri
}
