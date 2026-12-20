use std::{
    fs,
    path::{Path, PathBuf},
};

use serde::Deserialize;

const DEFAULT_CONFIG: &str = r#"# Maximum screencast capture rate. 0 disables the limit.
max_fps = 0

# Screencast buffer mode: auto, dmabuf, or shm.
screencast_buffer_mode = "auto"

# Lossless screenshot PNG compression: default or fast.
screenshot_png_compression = "default"
"#;

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum BufferMode {
    #[default]
    Auto,
    Dmabuf,
    Shm,
}

#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum PngCompression {
    #[default]
    Default,
    Fast,
}

impl From<PngCompression> for png::Compression {
    fn from(preset: PngCompression) -> Self {
        match preset {
            PngCompression::Default => Self::default(),
            PngCompression::Fast => Self::Fast,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub max_fps: u32,
    pub screencast_buffer_mode: BufferMode,
    pub screenshot_png_compression: PngCompression,
}

impl Config {
    pub fn load_or_create() -> anyhow::Result<Self> {
        let path = config_path()?;
        if !path.exists() {
            let parent = path
                .parent()
                .ok_or_else(|| anyhow::anyhow!("configuration path has no parent"))?;
            fs::create_dir_all(parent)?;
            fs::write(&path, DEFAULT_CONFIG)?;
        }

        let source = fs::read_to_string(&path)?;
        let config = toml::from_str(&source)
            .map_err(|err| anyhow::anyhow!("invalid configuration {}: {err}", path.display()))?;
        Ok(config)
    }
}

fn config_path() -> anyhow::Result<PathBuf> {
    if let Some(config_home) = non_empty_env("XDG_CONFIG_HOME") {
        return Ok(Path::new(&config_home)
            .join("shiny")
            .join("portal-config.toml"));
    }

    let home = non_empty_env("HOME")
        .ok_or_else(|| anyhow::anyhow!("neither XDG_CONFIG_HOME nor HOME is set"))?;
    Ok(Path::new(&home)
        .join(".config")
        .join("xdg-desktop-portal-shiny")
        .join("config.toml"))
}

fn non_empty_env(name: &str) -> Option<std::ffi::OsString> {
    std::env::var_os(name).filter(|value| !value.is_empty())
}
