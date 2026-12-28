//! Small helpers over zbus's blocking connection.

use std::sync::OnceLock;

use zbus::blocking::Connection;
use zvariant::{DynamicType, OwnedValue};

use crate::Result;

/// The system bus, connected once and shared.
pub fn system() -> Result<&'static Connection> {
    static SYSTEM: OnceLock<Connection> = OnceLock::new();
    if let Some(c) = SYSTEM.get() {
        return Ok(c);
    }
    let c = Connection::system()?;
    Ok(SYSTEM.get_or_init(|| c))
}

/// How long an answer that needs nobody may take.
pub(crate) const ANSWER: std::time::Duration = std::time::Duration::from_secs(10);

/// The session bus, connected once and shared.
pub fn session() -> Result<&'static Connection> {
    static SESSION: OnceLock<Connection> = OnceLock::new();
    if let Some(c) = SESSION.get() {
        return Ok(c);
    }
    // What is asked of the session bus (the keyring, dconf, the
    // environment) answers at once; nothing waits forever on a service
    // that never does.
    let c = zbus::blocking::connection::Builder::session()?.method_timeout(ANSWER).build()?;
    Ok(SESSION.get_or_init(|| c))
}

/// Call `method` and deserialize the reply.
pub fn call<B, R>(conn: &Connection, dest: &str, path: &str, iface: &str, method: &str, body: &B) -> Result<R>
where
    B: serde::Serialize + DynamicType,
    R: for<'d> serde::Deserialize<'d> + zvariant::Type,
{
    let reply = conn.call_method(Some(dest), path, Some(iface), method, body)?;
    reply.body().deserialize()
}

/// As [`call`], but the bus isn't to start `dest` for it: None while it
/// isn't running.
pub(crate) fn call_if_running<B, R>(conn: &Connection, dest: &str, path: &str, iface: &str, method: &str, body: &B) -> Result<Option<R>>
where
    B: serde::Serialize + DynamicType,
    R: for<'d> serde::Deserialize<'d> + zvariant::Type,
{
    use zbus::proxy::{CacheProperties, MethodFlags};
    let service = zbus::blocking::proxy::Builder::<zbus::blocking::Proxy>::new(conn).destination(dest)?.path(path)?.interface(iface)?.cache_properties(CacheProperties::No).build()?;
    let answer = service.inner().call_with_flags(method, MethodFlags::NoAutoStart.into(), body);
    // (zbus keeps the connection's time limit in `call_method` only.)
    let late = async {
        let Some(limit) = conn.inner().method_timeout() else { return std::future::pending().await };
        async_io::Timer::after(limit).await;
        Err(std::io::Error::from(std::io::ErrorKind::TimedOut).into())
    };
    match zbus::block_on(futures_lite::future::or(answer, late)) {
        // (Nobody has its name, as the different buses say it.)
        Err(zbus::Error::MethodError(name, ..)) if ["ServiceUnknown", "NameHasNoOwner"].iter().any(|n| name.as_str() == format!("org.freedesktop.DBus.Error.{n}")) => Ok(None),
        answer => answer,
    }
}

/// Read property `name` of `iface` on `path`.
pub fn property<T>(conn: &Connection, dest: &str, path: &str, iface: &str, name: &str) -> Result<T>
where
    T: TryFrom<OwnedValue>,
    <T as TryFrom<OwnedValue>>::Error: Into<zbus::Error>,
{
    let v: OwnedValue = call(conn, dest, path, "org.freedesktop.DBus.Properties", "Get", &(iface, name))?;
    T::try_from(v).map_err(Into::into)
}

/// Set property `name` of `iface` on `path`.
pub fn set_property<'a>(conn: &Connection, dest: &str, path: &str, iface: &str, name: &str, value: impl Into<zvariant::Value<'a>>) -> Result<()> {
    let v: zvariant::Value = value.into();
    call::<_, ()>(conn, dest, path, "org.freedesktop.DBus.Properties", "Set", &(iface, name, v))
}
