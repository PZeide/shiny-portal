use std::collections::HashMap;

use serde::Serialize;
use zbus::{OwnedVariant, Type};

pub mod request;
pub mod screen_cast;
pub mod screenshot;
pub mod session;

pub const PORTAL_DBUS_NAME: &str = "org.freedesktop.impl.portal.desktop.shiny";
pub const PORTAL_DBUS_PATH: &str = "/org/freedesktop/portal/desktop";

enum PortalResponse<T> {
    Success(T),
    Cancelled,
    Other,
}

#[derive(Serialize, Type)]
#[serde(untagged)]
#[zbus(signature = "a{sv}")]
enum PortalResults<T = HashMap<String, OwnedVariant>> {
    Data(T),
    Empty(HashMap<String, OwnedVariant>),
}

impl<T> PortalResponse<T> {
    fn into_reply(self) -> (u32, PortalResults<T>) {
        match self {
            Self::Success(data) => (0, PortalResults::Data(data)),
            Self::Cancelled => (1, PortalResults::Empty(HashMap::new())),
            Self::Other => (2, PortalResults::Empty(HashMap::new())),
        }
    }
}

async fn verify_frontend(
    connection: &zbus::Connection,
    header: &zbus::message::Header<'_>,
) -> zbus::fdo::Result<()> {
    let bus = zbus::fdo::DBusProxy::new(connection).await?;
    let owner = bus
        .get_name_owner(
            "org.freedesktop.portal.Desktop"
                .try_into()
                .expect("valid bus name"),
        )
        .await?;

    if header.sender().map(|name| name.as_str()) != Some(owner.as_str()) {
        return Err(zbus::fdo::Error::AccessDenied(
            "expected desktop portal frontend".into(),
        ));
    }

    Ok(())
}
