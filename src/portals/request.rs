use std::future::Future;

use tracing::warn;
use zbus::{ObjectPath, ObjectServer, Type, interface};

use super::{PortalResponse, PortalResults};
use tokio::sync::oneshot;

pub struct Request {
    cancel: Option<oneshot::Sender<()>>,
}

impl Request {
    async fn unregister(server: &ObjectServer, handle_path: &ObjectPath<'_>) -> zbus::Result<()> {
        match server.remove::<Self, _>(handle_path).await {
            Ok(_) | Err(zbus::Error::InterfaceNotFound) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub(super) async fn run<T, F>(
        server: &ObjectServer,
        handle_path: &ObjectPath<'_>,
        operation: F,
    ) -> zbus::fdo::Result<(u32, PortalResults<T>)>
    where
        T: Type + serde::Serialize,
        F: Future<Output = zbus::fdo::Result<PortalResponse<T>>>,
    {
        let (cancel, cancelled) = oneshot::channel();
        let request = Request {
            cancel: Some(cancel),
        };
        if server.at(handle_path, request).await?.is_some() {
            return Err(zbus::fdo::Error::Failed("request already exists".into()));
        }

        let result = tokio::select! {
            biased;
            _ = cancelled => Ok(PortalResponse::Cancelled),
            result = operation => result,
        };

        if let Err(cleanup_err) = Self::unregister(server, handle_path).await {
            if result.is_ok() {
                return Err(cleanup_err.into());
            }

            warn!("failed to unregister request {handle_path}: {cleanup_err}");
        }

        result.map(PortalResponse::into_reply)
    }
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    pub async fn close(
        &mut self,
        #[zbus(connection)] connection: &zbus::Connection,
        #[zbus(header)] header: zbus::message::Header<'_>,
    ) -> zbus::fdo::Result<()> {
        super::verify_frontend(connection, &header).await?;
        if let Some(cancel) = self.cancel.take() {
            let _ = cancel.send(());
        }

        Ok(())
    }
}
