//! Kache and Doctor both edit the build cache's settings.

use std::{io, path::Path};

/// Read-only lookups can follow a link to a regular settings file.
/// Never wait on a pipe or try to load an entire device as TOML.
pub fn settings_text(path: &Path) -> io::Result<String> {
    olo_xdg::reference::try_read_text(path, 1024 * 1024)
}

/// Only a missing file means factory settings. When editing, leave a
/// link or an unreadable file alone.
pub fn read_settings(path: &Path) -> io::Result<Option<String>> {
    match std::fs::symlink_metadata(path) {
        Ok(m) if m.is_file() => settings_text(path).map(Some),
        Ok(_) => Err(io::ErrorKind::InvalidInput.into()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e),
    }
}
