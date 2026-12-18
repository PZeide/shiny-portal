use super::selection::Selection;
use super::{PersistMode, ScreenCastOptions, SourceType};
use crate::common::wayland_capture::{DirectCapture, ToplevelInfo};
use enumflags2::BitFlags;
use serde::{Deserialize, Serialize};
use tracing::warn;
use zbus::{OwnedVariant, Str, Type};

#[derive(Serialize, Deserialize, Debug)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(super) enum RestoreTokenPayload {
    Monitor {
        monitor: String,
    },
    Window {
        #[serde(default)]
        identifier: Option<String>,
        class: String,
        title: String,
    },
}

#[derive(Serialize, Deserialize, Debug, Type)]
#[zbus(signature = "(suv)")]
pub(super) struct RestoreData {
    vendor: String,
    version: u32,
    data: OwnedVariant,
}

const RESTORE_DATA_VENDOR: &str = "shiny";
const RESTORE_DATA_VERSION: u32 = 1;

pub(super) fn restore_token_default(options: &ScreenCastOptions) -> Option<bool> {
    match options.persist_mode {
        PersistMode::DoNot => None,
        PersistMode::Application => Some(options.restore_data.is_none()),
        PersistMode::Explicit => Some(false),
    }
}

pub(super) fn restore_data_from_payload(payload: RestoreTokenPayload) -> Option<RestoreData> {
    let data = match serde_json::to_string(&payload) {
        Ok(data) => data,
        Err(err) => {
            warn!("failed to serialize restore token payload: {err}");
            return None;
        }
    };

    Some(RestoreData {
        vendor: RESTORE_DATA_VENDOR.into(),
        version: RESTORE_DATA_VERSION,
        data: Str::from(data).into(),
    })
}

pub(super) fn decode_restore_data(restore_data: &RestoreData) -> Option<RestoreTokenPayload> {
    if restore_data.vendor != RESTORE_DATA_VENDOR || restore_data.version != RESTORE_DATA_VERSION {
        warn!(
            "ignoring unsupported restore data vendor={} version={}",
            restore_data.vendor, restore_data.version
        );

        return None;
    }

    let data = match <&str>::try_from(&restore_data.data) {
        Ok(data) => data,
        Err(err) => {
            warn!("ignoring restore data with invalid payload type: {err}");
            return None;
        }
    };

    match serde_json::from_str(data) {
        Ok(payload) => Some(payload),
        Err(err) => {
            warn!("ignoring malformed restore data payload: {err}");
            None
        }
    }
}

pub(super) fn resolve_restore_payload(
    capture: &DirectCapture,
    source_types: BitFlags<SourceType>,
    payload: RestoreTokenPayload,
) -> Option<Selection> {
    match payload {
        RestoreTokenPayload::Monitor { monitor } => {
            if !source_types.contains(SourceType::Monitor) {
                warn!("ignoring restored monitor because monitor capture was not requested");
                return None;
            }

            let Some(output) = capture
                .outputs()
                .iter()
                .find(|output| output.name == monitor)
            else {
                warn!("restored monitor {monitor} is no longer available");
                return None;
            };

            Some(Selection::monitor(output, true))
        }
        RestoreTokenPayload::Window {
            identifier,
            class,
            title,
        } => {
            if !source_types.contains(SourceType::Window) {
                warn!("ignoring restored window because window capture was not requested");
                return None;
            }

            let windows = capture.toplevels();
            let window = match_window(windows, identifier.as_deref(), &class, &title)?;
            Some(Selection::window(window, true))
        }
    }
}

fn match_window<'a>(
    windows: &'a [ToplevelInfo],
    identifier: Option<&str>,
    class: &str,
    title: &str,
) -> Option<&'a ToplevelInfo> {
    let candidates = windows.iter().filter(|w| w.active);
    if let Some(original) = candidates
        .clone()
        .find(|w| !w.identifier.is_empty() && Some(w.identifier.as_str()) == identifier)
    {
        return Some(original);
    }

    if class.is_empty() || title.is_empty() {
        return None;
    }

    let mut matches = candidates.filter(|w| w.app_id == class && w.title == title);
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::net::UnixStream;
    use wayland_client::{Connection, Proxy};

    #[test]
    fn window_identity_survives_title_changes_and_legacy_matches_must_be_unique() {
        let (socket, _peer) = UnixStream::pair().unwrap();
        let conn = Connection::from_socket(socket).unwrap();
        let window = |id: &str, title: &str| ToplevelInfo {
            handle: Proxy::inert(conn.backend().downgrade()),
            app_id: "editor".into(),
            title: title.into(),
            identifier: id.into(),
            active: true,
        };

        let windows = [
            window("a", "Draft"),
            window("b", "Draft"),
            window("c", "Notes"),
        ];

        let matched =
            |id, app, title| match_window(&windows, id, app, title).map(|w| w.identifier.as_str());

        assert_eq!(matched(Some("c"), "", "Old title"), Some("c"));
        assert_eq!(matched(Some("gone"), "editor", "Notes"), Some("c"));
        assert_eq!(matched(None, "editor", "Missing"), None);
        assert_eq!(matched(None, "editor", "Draft"), None);
    }

    #[test]
    fn version_one_tokens_without_an_identifier_still_decode() {
        let data = RestoreData {
            vendor: RESTORE_DATA_VENDOR.into(),
            version: 1,
            data: Str::from(r#"{"type":"window","class":"editor","title":"Draft"}"#).into(),
        };

        assert!(matches!(
            decode_restore_data(&data),
            Some(RestoreTokenPayload::Window {
                identifier: None,
                ..
            })
        ));

        let mut options = ScreenCastOptions {
            persist_mode: PersistMode::Application,
            ..Default::default()
        };

        assert_eq!(restore_token_default(&options), Some(true));
        options.restore_data = Some(data);
        assert_eq!(restore_token_default(&options), Some(false));
        options.persist_mode = PersistMode::DoNot;
        assert_eq!(restore_token_default(&options), None);
    }
}
