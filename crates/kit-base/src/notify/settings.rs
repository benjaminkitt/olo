//! Notifications, Deskbar, Preferences and the keyboard shortcut edit
//! the same file. Queue reads and edits in order, including across an
//! in-place upgrade. The folder lock protects the whole read and edit.

use olo_protocol::NotificationSettings;
use std::{fs, io, os::unix::fs::OpenOptionsExt as _, sync::Arc, time::Duration};

/// Register before the initial read. A file event can arrive while
/// another program still holds the folder lock.
pub fn follow(tell: impl Fn(io::Result<NotificationSettings>) + Send + Sync + 'static) -> Option<crate::watch::Watch> {
    let tell = Arc::new(tell);
    crate::watch::follow([NotificationSettings::path()], move |_| {
        let tell = tell.clone();
        crate::store::edit(move || tell(NotificationSettings::try_load()));
    })
}

/// Apply the control's change to the latest settings, then tell the
/// caller what was saved. The caller can keep showing its local edits
/// until the last one completes.
pub fn edit(change: impl FnOnce(&mut NotificationSettings) + Send + 'static, done: impl FnOnce(io::Result<NotificationSettings>) + Send + 'static) {
    crate::store::edit(move || {
        let result = update(change);
        if let Err(e) = &result {
            tracing::warn!("notification settings: {e}");
        }
        done(result);
    });
}

fn update(change: impl FnOnce(&mut NotificationSettings)) -> io::Result<NotificationSettings> {
    let path = NotificationSettings::path();
    let folder = path.parent().ok_or(io::ErrorKind::InvalidInput)?;
    fs::create_dir_all(folder)?;
    let lock = fs::File::options().read(true).custom_flags(libc::O_DIRECTORY | libc::O_NONBLOCK | libc::O_NOFOLLOW).open(folder)?;
    if !crate::store::lock_folder(&lock, Duration::from_secs(5))? {
        return Err(io::Error::new(io::ErrorKind::TimedOut, "another writer still holds the notification settings folder"));
    }
    let mut settings = NotificationSettings::try_load()?;
    change(&mut settings);
    settings.save()?;
    Ok(settings)
}
