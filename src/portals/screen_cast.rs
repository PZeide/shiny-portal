mod restore;
mod selection;

use restore::{RestoreData, restore_data_from_payload};
use std::collections::HashMap;

use enumflags2::{BitFlags, bitflags};
use serde::Serialize;
use serde_repr::{Deserialize_repr as DeserializeRepr, Serialize_repr as SerializeRepr};
use tracing::{debug, info, warn};
use zbus::{
    Connection, DeserializeDict, ObjectPath, OwnedObjectPath, SerializeDict, Type, Variant,
    interface,
};

use crate::{
    common::{pipewire_cast::ScreencastThread, shell_ipc::ShinyShell},
    config::Config,
    portals::{PortalResponse, PortalResults, request::Request, session::Session},
};

#[bitflags(default = Monitor | Window)]
#[derive(PartialEq, Eq, Copy, Clone, SerializeRepr, DeserializeRepr, Debug, Type)]
#[repr(u32)]
enum SourceType {
    Monitor = 1,
    Window = 2,
    Virtual = 4,
}

#[bitflags(default = Hidden)]
#[derive(PartialEq, Eq, Copy, Clone, SerializeRepr, DeserializeRepr, Debug, Type)]
#[repr(u32)]
enum CursorMode {
    Hidden = 1,
    Embedded = 2,
    Metadata = 4,
}

#[derive(Default, PartialEq, Eq, Copy, Clone, SerializeRepr, DeserializeRepr, Debug, Type)]
#[repr(u32)]
pub enum PersistMode {
    #[default]
    DoNot = 0,
    Application = 1,
    Explicit = 2,
}

#[derive(SerializeDict, Debug, Type)]
#[zbus(signature = "a{sv}")]
struct CreateSessionResult {
    session_id: String,
}

#[derive(DeserializeDict, Debug, Type)]
#[zbus(signature = "a{sv}")]
struct SelectSourcesOptions {
    types: Option<u32>,
    multiple: Option<bool>,
    cursor_mode: Option<CursorMode>,
    restore_data: Option<RestoreData>,
    persist_mode: Option<PersistMode>,
}

#[derive(SerializeDict, Debug, Type)]
#[zbus(signature = "a{sv}")]
struct StreamProperties {
    position: Option<(i32, i32)>,
    size: Option<(i32, i32)>,
    source_type: SourceType,
    mapping_id: Option<String>,
    #[zbus(rename = "pipewire-serial")]
    pipewire_serial: Option<u64>,
}

#[derive(Serialize, Debug, Type)]
struct Stream(u32, StreamProperties);

#[derive(SerializeDict, Debug, Type)]
#[zbus(signature = "a{sv}")]
struct StartResult {
    streams: Vec<Stream>,
    persist_mode: Option<PersistMode>,
    restore_data: Option<RestoreData>,
}

#[derive(Debug)]
struct ScreenCastOptions {
    source_types: BitFlags<SourceType>,
    cursor_mode: CursorMode,
    persist_mode: PersistMode,
    restore_data: Option<RestoreData>,
}

impl Default for ScreenCastOptions {
    fn default() -> Self {
        Self {
            source_types: SourceType::Monitor | SourceType::Window,
            cursor_mode: CursorMode::Hidden,
            persist_mode: PersistMode::DoNot,
            restore_data: None,
        }
    }
}

struct ScreenCastSession {
    app_id: String,
    session_handle: OwnedObjectPath,
    options: Option<ScreenCastOptions>,
    closed: tokio::sync::watch::Sender<bool>,
    cast_thread: Option<ScreencastThread>,
}

pub struct ScreenCastPortal {
    shell: ShinyShell,
    config: Config,
}

impl ScreenCastPortal {
    pub fn new(config: Config) -> Self {
        Self {
            shell: ShinyShell,
            config,
        }
    }

    async fn start_stream(
        &self,
        options: ScreenCastOptions,
        parent_window: String,
    ) -> anyhow::Result<Option<(ScreencastThread, StartResult)>> {
        let Some((capture, source)) =
            selection::select(&self.shell, &options, parent_window).await?
        else {
            return Ok(None);
        };
        let source_type = source.source_type();
        let thread = ScreencastThread::start_cast(
            options.cursor_mode == CursorMode::Embedded,
            source.target,
            capture,
            self.config,
        )
        .await?;
        let properties = StreamProperties {
            position: source.position,
            size: source.size,
            source_type,
            mapping_id: None,
            pipewire_serial: thread.pipewire_serial(),
        };
        let restore_data = if options.persist_mode != PersistMode::DoNot && source.remember {
            restore_data_from_payload(source.identity)
        } else {
            None
        };
        let result = StartResult {
            streams: vec![Stream(thread.node_id(), properties)],
            persist_mode: restore_data.as_ref().map(|_| options.persist_mode),
            restore_data,
        };
        Ok(Some((thread, result)))
    }
}

#[interface(name = "org.freedesktop.impl.portal.ScreenCast")]
impl ScreenCastPortal {
    #[zbus(property)]
    async fn available_source_types(&self) -> u32 {
        (SourceType::Monitor | SourceType::Window).bits()
    }

    #[zbus(property)]
    async fn available_cursor_modes(&self) -> u32 {
        (CursorMode::Hidden | CursorMode::Embedded).bits()
    }

    #[zbus(property, name = "version")]
    async fn version(&self) -> u32 {
        6
    }

    #[zbus(out_args("response", "results"))]
    async fn create_session(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: String,
        _options: HashMap<String, Variant<'_>>,
    ) -> zbus::fdo::Result<(u32, PortalResults<CreateSessionResult>)> {
        super::verify_frontend(connection, &header).await?;
        info!("creating screencast session for app {app_id} at {session_handle}");

        Request::run(connection.object_server(), &request_handle, async {
            Session::register(
                connection.object_server(),
                &session_handle,
                ScreenCastSession {
                    app_id,
                    session_handle: session_handle.to_owned().into(),
                    options: Some(ScreenCastOptions::default()),
                    closed: tokio::sync::watch::channel(false).0,
                    cast_thread: None,
                },
                |inner| {
                    let session_handle = inner.session_handle.clone();
                    inner.closed.send_replace(true);
                    let thread = inner.cast_thread.take();

                    async move {
                        info!("removing screencast session {session_handle:?}");
                        if let Some(thread) = thread {
                            debug!("stopping active pw stream for {session_handle:?}");
                            thread.stop();
                        }
                    }
                },
            )
            .await?;

            Ok(PortalResponse::Success(CreateSessionResult {
                session_id: session_handle.to_string(),
            }))
        })
        .await
    }

    #[zbus(out_args("response", "results"))]
    async fn select_sources(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: String,
        options: SelectSourcesOptions,
    ) -> zbus::fdo::Result<(u32, PortalResults)> {
        super::verify_frontend(connection, &header).await?;
        info!("selecting screencast sources for app {app_id} in {session_handle}");
        Request::run(connection.object_server(), &request_handle, async {
            let Some(session_interface) =
                Session::<ScreenCastSession>::get(connection.object_server(), &session_handle)
                    .await
            else {
                warn!("session {session_handle:?} not found");
                return Ok(PortalResponse::Other);
            };

            let mut session = session_interface.get_mut().await;
            if session.inner.app_id != app_id {
                return Err(zbus::fdo::Error::AccessDenied(
                    "session owner mismatch".into(),
                ));
            }

            let Some(settings) = session.inner.options.as_mut() else {
                return Ok(PortalResponse::Other);
            };
            if let Some(types) = options.types {
                settings.source_types = BitFlags::from_bits(types).map_err(|_| {
                    zbus::fdo::Error::InvalidArgs(format!("unknown source type bits in {types:#x}"))
                })?;
            }

            if options.multiple == Some(true) {
                warn!(
                    "multiple source selection is not supported; only one source will be returned"
                );
            }

            if let Some(mode) = options.cursor_mode {
                if mode == CursorMode::Metadata {
                    warn!("metadata cursor mode is unsupported; using embedded cursor mode");
                    settings.cursor_mode = CursorMode::Embedded;
                } else {
                    settings.cursor_mode = mode;
                }
            }

            if let Some(restore_data) = options.restore_data {
                settings.restore_data = Some(restore_data);
            }

            if let Some(mode) = options.persist_mode {
                settings.persist_mode = mode;
            }

            Ok(PortalResponse::Success(HashMap::new()))
        })
        .await
    }

    // The portal D-Bus interface fixes the method signature.
    #[allow(clippy::too_many_arguments)]
    #[zbus(out_args("response", "results"))]
    async fn start(
        &self,
        #[zbus(connection)] connection: &Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
        request_handle: ObjectPath<'_>,
        session_handle: ObjectPath<'_>,
        app_id: String,
        parent_window: String,
        _options: HashMap<String, Variant<'_>>,
    ) -> zbus::fdo::Result<(u32, PortalResults<StartResult>)> {
        super::verify_frontend(connection, &header).await?;
        info!("starting screencast for app {app_id} in {session_handle}");
        Request::run(connection.object_server(), &request_handle, async {
            let Some(session_interface) =
                Session::<ScreenCastSession>::get(connection.object_server(), &session_handle)
                    .await
            else {
                warn!("session {session_handle:?} not found");
                return Ok(PortalResponse::Other);
            };

            let mut session = session_interface.get_mut().await;
            if session.inner.app_id != app_id {
                return Err(zbus::fdo::Error::AccessDenied(
                    "session owner mismatch".into(),
                ));
            }

            if *session.inner.closed.borrow() {
                return Ok(PortalResponse::Cancelled);
            }

            let Some(options) = session.inner.options.take() else {
                return Ok(PortalResponse::Other);
            };

            let mut closed = session.inner.closed.subscribe();
            drop(session);

            tokio::select! {
                biased;
                _ = closed.changed() => Ok(PortalResponse::Cancelled),
                result = self.start_stream(options, parent_window) => {
                    match result {
                        Ok(Some((thread, result))) => {
                            let mut session = session_interface.get_mut().await;
                            if *session.inner.closed.borrow() {
                                return Ok(PortalResponse::Cancelled);
                            }

                            session.inner.cast_thread = Some(thread);
                            Ok(PortalResponse::Success(result))
                        }
                        Ok(None) => Ok(PortalResponse::Cancelled),
                        Err(err) => {
                            warn!("cannot start screencast: {err:#}");
                            Ok(PortalResponse::Other)
                        }
                    }
                }
            }
        })
        .await
    }
}
