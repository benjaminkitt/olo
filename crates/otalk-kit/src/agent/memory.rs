//! Resume keeps only the identity of a tab. Prompts, terminal contents
//! and working directories never go into this index.

use std::{
    collections::BTreeMap,
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, Weak},
};

use anyhow::{Result, ensure};
use serde::{Serialize, de::DeserializeOwned};

use super::{
    Request,
    local::{Harness, Target},
};

#[derive(Clone)]
pub(super) struct Files {
    folder: PathBuf,
    tab: String,
    split: &'static str,
}

// An older picker may finish saving after a newer one has chosen another tab.
// The window only registers the selection. File operations run on workers.
static CHOSEN: Mutex<BTreeMap<PathBuf, Weak<Target>>> = Mutex::new(BTreeMap::new());
static WRITER: Mutex<()> = Mutex::new(());

impl Files {
    pub fn new(request: &Request, companion: &str) -> Self {
        Self { folder: request.profile.join("agent-tabs"), tab: blake3::hash(request.id.as_bytes()).to_hex().to_string(), split: if companion == "Preview" { "new-width" } else { "ask-width" } }
    }

    fn private(&self) -> Result<()> {
        let info = fs::symlink_metadata(&self.folder)?;
        ensure!(
            info.is_dir() && info.uid() == rustix::process::geteuid().as_raw() && info.mode() & 0o077 == 0 && self.folder.canonicalize()? == self.folder,
            "Check the permissions of the agent-tabs folder in this profile."
        );
        Ok(())
    }

    fn read<T: DeserializeOwned>(&self, name: &str) -> Option<T> {
        self.private().ok()?;
        let file = OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(self.folder.join(name)).ok()?;
        let meta = file.metadata().ok()?;
        if !meta.is_file() || meta.len() > 8192 || meta.uid() != rustix::process::geteuid().as_raw() || meta.mode() & 0o077 != 0 {
            return None;
        }
        let mut bytes = Vec::new();
        file.take(8193).read_to_end(&mut bytes).ok()?;
        serde_json::from_slice(&bytes).ok()
    }

    fn save(&self, name: &str, value: impl Serialize) -> Result<()> {
        if !self.folder.try_exists()? {
            // Another request can create the folder while this one opens.
            if let Err(e) = DirBuilder::new().mode(0o700).create(&self.folder)
                && e.kind() != std::io::ErrorKind::AlreadyExists
            {
                return Err(e.into());
            }
        }
        self.private()?;
        let mut temp = tempfile::NamedTempFile::new_in(&self.folder)?;
        temp.write_all(&serde_json::to_vec(&value)?)?;
        temp.persist(self.folder.join(Path::new(name)))?;
        Ok(())
    }

    fn pending(&self, name: &str) -> Option<Arc<Target>> {
        CHOSEN.lock().unwrap_or_else(|e| e.into_inner()).get(&self.folder.join(name))?.upgrade()
    }

    pub fn load(&self) -> (Option<Target>, Option<Harness>, Option<f32>) {
        let resume = self.pending(&self.tab).map(|t| (*t).clone()).or_else(|| self.read(&self.tab));
        let previous = self.pending("agent").map(|t| t.harness).or_else(|| self.read("agent"));
        (resume, previous, self.read::<f32>(self.split).filter(|n| n.is_finite() && (0.05..=0.95).contains(n)))
    }

    pub fn remember(self, target: Target) -> impl FnOnce() -> bool {
        let target = Arc::new(target);
        {
            let mut current = CHOSEN.lock().unwrap_or_else(|e| e.into_inner());
            current.retain(|_, t| t.strong_count() != 0);
            current.insert(self.folder.join(&self.tab), Arc::downgrade(&target));
            current.insert(self.folder.join("agent"), Arc::downgrade(&target));
        }
        move || {
            let _write = WRITER.lock().unwrap_or_else(|e| e.into_inner());
            let latest = |name| self.pending(name).is_some_and(|t| Arc::ptr_eq(&t, &target));
            // Each request remembers its own tab. All requests in a profile
            // share the last agent shown in the picker.
            if latest(&self.tab) && self.save(&self.tab, &*target).is_err() {
                return false;
            }
            !latest("agent") || self.save("agent", target.harness).is_ok()
        }
    }

    pub fn width(&self, fraction: f32) {
        let _ = self.save(self.split, fraction);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    fn selected(id: &str, harness: Harness) -> Target {
        serde_json::from_value(serde_json::json!({
            "session_id": "session", "window_id": id, "block_id": "block", "harness": harness,
            "pid": 1, "start_ticks": 1, "image": vec![0u8; 32], "server": vec![0u8; 32],
        }))
        .unwrap()
    }

    #[test]
    fn each_request_keeps_its_tab_and_the_profile_remembers_the_last_choice() {
        let profile = tempfile::tempdir().unwrap();
        let files = |tab: &str| Files { folder: profile.path().join("agent-tabs"), tab: tab.into(), split: "ask-width" };
        let first = files("a").remember(selected("first", Harness::Claude));
        let last = files("b").remember(selected("last", Harness::Codex));
        assert_eq!(files("a").load().1, Some(Harness::Codex));
        assert!(last());
        assert!(first());
        let (first, previous, _) = files("a").load();
        assert_eq!(first.unwrap().window_id, "first");
        assert_eq!(files("b").load().0.unwrap().window_id, "last");
        assert_eq!(previous, Some(Harness::Codex));
    }

    #[test]
    fn resume_uses_the_latest_tab_even_if_the_earlier_picker_saves_last() {
        let profile = tempfile::tempdir().unwrap();
        let files = || Files { folder: profile.path().join("agent-tabs"), tab: "request".into(), split: "ask-width" };
        let old = files().remember(selected("old", Harness::Claude));
        let current = files().remember(selected("current", Harness::Claude));
        assert_eq!(files().load().0.unwrap().window_id, "current");
        assert!(current());
        assert!(old());
        assert_eq!(files().load().0.unwrap().window_id, "current");
    }

    #[test]
    fn a_request_cannot_redirect_session_preferences() {
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let request = Request {
            launch: std::sync::Arc::new(|| unreachable!()),
            handoff: olo_rex_manage::Otalk { folder: outside.path().into(), title: "Hours".into(), prompt: "Details".into() },
            id: "/../escape".into(),
            profile: profile.path().to_owned(),
        };
        let files = Files::new(&request, "Review");
        assert_eq!(files.tab.len(), 64);
        symlink(outside.path(), &files.folder).unwrap();
        assert!(files.save("agent", Harness::Claude).is_err());
        assert!(outside.path().read_dir().unwrap().next().is_none());
        fs::remove_file(&files.folder).unwrap();
        files.save("agent", Harness::Pi).unwrap();
        files.width(0.6);
        assert_eq!(files.load().1, Some(Harness::Pi));
        assert_eq!(files.load().2, Some(0.6));
        assert_eq!(Files::new(&request, "Preview").load().2, None);
    }
}
