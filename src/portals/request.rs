use std::future::Future;

use tracing::warn;
use zbus::{ObjectServer, interface};
use zvariant::{ObjectPath, OwnedObjectPath};

pub struct Request {
    handle_path: OwnedObjectPath,
}

impl Request {
    async fn register(server: &ObjectServer, handle_path: &ObjectPath<'_>) -> zbus::Result<()> {
        let request = Request {
            handle_path: handle_path.to_owned().into(),
        };

        if server.at(handle_path, request).await? {
            Ok(())
        } else {
            Err(zbus::Error::Failure("request already exists".into()))
        }
    }

    async fn unregister(server: &ObjectServer, handle_path: &ObjectPath<'_>) -> zbus::Result<()> {
        match server.remove::<Self, _>(handle_path).await {
            Ok(_) | Err(zbus::Error::InterfaceNotFound) => Ok(()),
            Err(err) => Err(err),
        }
    }

    pub async fn run<T, F>(
        server: &ObjectServer,
        handle_path: &ObjectPath<'_>,
        operation: F,
    ) -> zbus::fdo::Result<T>
    where
        F: Future<Output = zbus::fdo::Result<T>>,
    {
        Self::register(server, handle_path).await?;
        let result = operation.await;

        if let Err(cleanup_err) = Self::unregister(server, handle_path).await {
            if result.is_ok() {
                return Err(cleanup_err.into());
            }

            warn!("failed to unregister request {handle_path}: {cleanup_err}");
        }

        result
    }
}

#[interface(name = "org.freedesktop.impl.portal.Request")]
impl Request {
    pub async fn close(
        &mut self,
        #[zbus(object_server)] server: &ObjectServer,
    ) -> zbus::fdo::Result<()> {
        Self::unregister(server, &self.handle_path).await?;
        Ok(())
    }
}
