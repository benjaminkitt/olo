//! An application can show its icon in Deskbar's running list, tray or
//! both. Desktops that only support StatusNotifierItem see a normal tray
//! icon. Dropping the handle withdraws the item.

use futures_lite::{StreamExt, future};
use std::sync::{Arc, Mutex};
use zbus::{Connection, connection::Builder, fdo::DBusProxy};

const WATCHER: &str = "org.kde.StatusNotifierWatcher";
const ITEM: &str = "org.kde.StatusNotifierItem";
const PATH: &str = "/StatusNotifierItem";

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Placement {
    Applications,
    Both,
    Tray,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Appearance {
    pub placement: Placement,
    pub icon: &'static str,
}

impl Appearance {
    fn status(self) -> &'static str {
        if self.placement == Placement::Applications { "Passive" } else { "Active" }
    }
}

struct Item {
    id: &'static str,
    title: String,
    current: Arc<Mutex<Appearance>>,
    open: Box<dyn Fn() + Send + Sync>,
}

impl Item {
    fn appearance(&self) -> Appearance {
        *self.current.lock().unwrap_or_else(|e| e.into_inner())
    }
}

#[zbus::interface(name = "org.kde.StatusNotifierItem")]
impl Item {
    #[zbus(property)]
    fn id(&self) -> &str {
        self.id
    }

    #[zbus(property)]
    fn category(&self) -> &str {
        "ApplicationStatus"
    }

    #[zbus(property)]
    fn title(&self) -> &str {
        &self.title
    }

    #[zbus(property)]
    fn icon_name(&self) -> &str {
        self.appearance().icon
    }

    #[zbus(property)]
    fn status(&self) -> &str {
        self.appearance().status()
    }

    #[zbus(property, name = "XOloDeskbarMode")]
    fn placement(&self) -> &str {
        match self.appearance().placement {
            Placement::Applications => "app",
            Placement::Both => "both",
            Placement::Tray => "tray",
        }
    }

    #[zbus(property)]
    fn item_is_menu(&self) -> bool {
        false
    }

    fn activate(&self, _x: i32, _y: i32) {
        (self.open)();
    }

    fn context_menu(&self, x: i32, y: i32) {
        self.activate(x, y);
    }
}

pub struct DeskbarItem {
    updates: async_channel::Sender<Appearance>,
}

impl DeskbarItem {
    /// Opens a private connection off the UI thread. The callback runs
    /// on the bus executor and should post a message to the application.
    pub fn publish(id: &'static str, title: String, initial: Appearance, open: impl Fn() + Send + Sync + 'static) -> std::io::Result<Self> {
        let (updates, inbox) = async_channel::bounded(1);
        let item = Item { id, title, current: Arc::new(Mutex::new(initial)), open: Box::new(open) };
        std::thread::Builder::new().name("deskbar-item".into()).spawn(move || {
            if let Err(error) = async_io::block_on(serve(item, inbox)) {
                tracing::debug!(%error, "Deskbar disconnected");
            }
        })?;
        Ok(Self { updates })
    }

    /// Replace any pending redraw with the most recent choice.
    pub fn show(&self, appearance: Appearance) -> bool {
        self.updates.force_send(appearance).is_ok()
    }

    /// Withdraw the item when the last window closes, even if the
    /// process stays alive to serve the clipboard.
    pub fn withdraw(&self) {
        self.updates.close();
    }
}

async fn register(bus: &Connection) {
    let registration = bus.call_method(Some(WATCHER), "/StatusNotifierWatcher", Some(WATCHER), "RegisterStatusNotifierItem", &(PATH,)).await;
    if let Err(error) = registration {
        tracing::debug!(%error, "Deskbar could not add the item");
    }
}

async fn serve(item: Item, inbox: async_channel::Receiver<Appearance>) -> zbus::Result<()> {
    let current = item.current.clone();
    let bus = Builder::session()?.serve_at(PATH, item)?.build().await?;
    let dbus = DBusProxy::new(&bus).await?;
    let mut owners = dbus.receive_name_owner_changed_with_args(&[(0, WATCHER)]).await?;
    if dbus.name_has_owner(WATCHER.try_into()?).await? {
        register(&bus).await;
    }
    enum Event {
        Owner(bool),
        Changed(Appearance),
    }
    loop {
        let event =
            future::or(async { inbox.recv().await.ok().map(Event::Changed) }, async { owners.next().await.map(|change| Event::Owner(change.args().is_ok_and(|a| a.new_owner().is_some()))) }).await;
        match event {
            None => return Ok(()),
            Some(Event::Owner(false)) => {}
            Some(Event::Owner(true)) => register(&bus).await,
            Some(Event::Changed(next)) => {
                let old = std::mem::replace(&mut *current.lock().unwrap_or_else(|e| e.into_inner()), next);
                if next.placement != old.placement {
                    bus.emit_signal(None::<&str>, PATH, ITEM, "NewStatus", &(next.status(),)).await?;
                }
                if next.icon != old.icon {
                    bus.emit_signal(None::<&str>, PATH, ITEM, "NewIcon", &()).await?;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};

    #[test]
    fn one_click_opens_the_app_and_only_the_latest_change_waits_for_deskbar() {
        let calls = Arc::new(AtomicUsize::new(0));
        let count = calls.clone();
        let initial = Appearance { icon: "terminal", placement: Placement::Applications };
        let item = Item {
            id: "terminal",
            title: "Terminal".into(),
            current: Arc::new(Mutex::new(initial)),
            open: Box::new(move || {
                count.fetch_add(1, Ordering::Relaxed);
            }),
        };
        assert_eq!((item.placement(), item.status()), ("app", "Passive"));
        let (updates, inbox) = async_channel::bounded(1);
        let handle = DeskbarItem { updates };
        for (placement, expected) in [(Placement::Tray, "tray"), (Placement::Both, "both")] {
            assert!(handle.show(initial));
            assert!(handle.show(Appearance { icon: "folder", placement }));
            *item.current.lock().unwrap() = inbox.try_recv().unwrap();
            assert!(inbox.is_empty());
            assert_eq!((item.placement(), item.status(), item.icon_name()), (expected, "Active", "folder"));
        }
        item.activate(100, 40);
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        handle.withdraw();
        assert!(inbox.is_closed());
        assert!(!handle.show(initial));
    }
}
