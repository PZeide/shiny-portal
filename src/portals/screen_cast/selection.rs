use super::{
    ScreenCastOptions, SourceType,
    restore::{
        RestoreTokenPayload, decode_restore_data, resolve_restore_payload, restore_token_default,
    },
};
use crate::common::{
    shell_ipc::{SelectionResult, SharePickerOptions, SharePickerResult, ShinyShell},
    wayland_capture::{CaptureTarget, DirectCapture, OutputInfo, ToplevelInfo},
};

pub(super) struct Selection {
    pub target: CaptureTarget,
    pub identity: RestoreTokenPayload,
    pub remember: bool,
    pub position: Option<(i32, i32)>,
    pub size: Option<(i32, i32)>,
}

impl Selection {
    pub fn monitor(output: &OutputInfo, remember: bool) -> Self {
        Self {
            target: CaptureTarget::Output(output.output.clone()),
            identity: RestoreTokenPayload::Monitor {
                monitor: output.name.clone(),
            },
            remember,
            position: output.logical_position,
            size: output.logical_size,
        }
    }

    pub fn window(window: &ToplevelInfo, remember: bool) -> Self {
        Self {
            target: CaptureTarget::Toplevel(window.handle.clone()),
            identity: RestoreTokenPayload::Window {
                identifier: Some(window.identifier.clone()),
                class: window.app_id.clone(),
                title: window.title.clone(),
            },
            remember,
            position: None,
            size: None,
        }
    }

    pub fn source_type(&self) -> SourceType {
        match self.target {
            CaptureTarget::Output(_) => SourceType::Monitor,
            CaptureTarget::Toplevel(_) => SourceType::Window,
        }
    }
}

pub(super) async fn select(
    shell: &ShinyShell,
    options: &ScreenCastOptions,
    parent_window: String,
) -> anyhow::Result<Option<(DirectCapture, Selection)>> {
    if let Some(payload) = options.restore_data.as_ref().and_then(decode_restore_data) {
        let capture = DirectCapture::connect().await?;
        if let Some(selection) = resolve_restore_payload(&capture, options.source_types, payload) {
            return Ok(Some((capture, selection)));
        }
    }

    let allow_monitor = options.source_types.contains(SourceType::Monitor);
    let allow_window = options.source_types.contains(SourceType::Window);
    anyhow::ensure!(
        allow_monitor || allow_window,
        "no supported source types requested"
    );
    let result = shell
        .share_picker(SharePickerOptions {
            allow_monitor: Some(allow_monitor),
            allow_window: Some(allow_window),
            allow_custom_region: Some(false),
            allow_restore_token_default: restore_token_default(options),
            dialog_parent_window_handle: Some(parent_window),
        })
        .await?;

    let SharePickerResult::Selected { result, .. } = result else {
        return Ok(None);
    };

    // Outputs and windows may have changed while the picker was open.
    let capture = DirectCapture::connect().await?;
    let selection = match result {
        SelectionResult::Monitor {
            monitor,
            allow_restore_token,
        } if allow_monitor => capture
            .outputs()
            .iter()
            .find(|o| o.name == monitor)
            .map(|o| Selection::monitor(o, allow_restore_token)),
        SelectionResult::Window {
            stable_id,
            allow_restore_token,
            ..
        } if allow_window => capture
            .toplevels()
            .iter()
            .find(|w| w.identifier == stable_id)
            .map(|w| Selection::window(w, allow_restore_token)),
        _ => None,
    };

    selection
        .map(|selection| Some((capture, selection)))
        .ok_or_else(|| anyhow::anyhow!("selected source is unavailable"))
}
