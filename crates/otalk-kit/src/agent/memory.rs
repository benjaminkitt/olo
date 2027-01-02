//! What OTalk remembers of the tab that works on a request, and how the
//! person likes to see it. Prompts, terminal contents and working
//! directories never go into these files.

use std::{
    fs::{self, DirBuilder, OpenOptions},
    io::{Read, Write},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime, UNIX_EPOCH},
};

use anyhow::{Result, ensure};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

const WIDTH: &str = "new-width";
const SHOWN: &str = "show-terminal";

/// A tab in Rex, by the names its server gave it.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Tab {
    pub session_id: String,
    pub window_id: String,
    pub block_id: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub(super) struct Kept {
    pub tab: Option<Tab>,
    /// Claude Code’s own ID for the conversation, so that asking again
    /// goes on in it.
    pub conversation: Option<String>,
    asked: u64,
    /// The tab runs `claude auth login`.
    pub signing_in: bool,
}

impl Kept {
    pub fn new(tab: Tab, conversation: Option<String>, signing_in: bool) -> Self {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).unwrap_or_default();
        Self { tab: Some(tab), conversation, asked: now.as_millis().try_into().unwrap_or_default(), signing_in }
    }

    pub fn asked(&self) -> SystemTime {
        UNIX_EPOCH + Duration::from_millis(self.asked)
    }

    /// The tab is closed. Claude Code can still go on in the conversation.
    pub fn closed(self) -> Self {
        Self { tab: None, signing_in: false, ..self }
    }
}

#[derive(Clone)]
pub(super) struct Files {
    folder: PathBuf,
    request: String,
}

impl Files {
    pub fn new(profile: &Path, request: &str) -> Self {
        Self { folder: profile.join("agent-tabs"), request: blake3::hash(request.as_bytes()).to_hex().to_string() }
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
        temp.persist(self.folder.join(name))?;
        Ok(())
    }

    /// The file of this request, for a watch.
    pub fn path(&self) -> PathBuf {
        self.folder.join(&self.request)
    }

    /// The January 1, 2027 release let a person choose among five agents and
    /// kept their tabs here. Those files name no tab and no conversation that
    /// OTalk can use. It leaves the tabs alone.
    pub fn kept(&self) -> Kept {
        self.read(&self.request).unwrap_or_default()
    }

    pub fn keep(&self, kept: &Kept) -> Result<()> {
        self.save(&self.request, kept)
    }

    pub fn forget(&self) {
        if self.private().is_ok() {
            let _ = fs::remove_file(self.path());
        }
    }

    /// The terminal’s share of New App.
    pub fn share(&self) -> Option<f32> {
        self.read::<f32>(WIDTH).filter(|n| n.is_finite() && (0.05..=0.95).contains(n))
    }

    pub fn keep_share(&self, share: f32) {
        let _ = self.save(WIDTH, share);
    }

    pub fn shown(&self) -> bool {
        self.read(SHOWN).unwrap_or(false)
    }

    pub fn keep_shown(&self, shown: bool) {
        let _ = self.save(SHOWN, shown);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt as _, symlink};

    /// As the January 1 release wrote it for a request it gave to Codex.
    const JANUARY: &str = r#"{"session_id":"s","window_id":"w","block_id":"b","harness":"Codex","pid":41,"start_ticks":8,"image":[1,2],"server":[3,4]}"#;

    #[test]
    fn a_tab_of_another_agent_from_an_earlier_release_is_left_alone() {
        let profile = tempfile::tempdir().unwrap();
        let root = profile.path().canonicalize().unwrap();
        let files = Files::new(&root, "change/hours/window-1");
        files.keep(&Kept::default()).unwrap();
        for file in [JANUARY.to_owned(), JANUARY.replace("Codex", "Claude")] {
            fs::write(files.path(), &file).unwrap();
            fs::set_permissions(files.path(), fs::Permissions::from_mode(0o600)).unwrap();
            assert_eq!(files.kept(), Kept::default(), "{file}");
        }
        // Asking Claude Code for the same request replaces the file.
        let tab = Tab { session_id: "s".into(), window_id: "w2".into(), block_id: "b2".into() };
        let kept = Kept::new(tab, Some("c".into()), false);
        files.keep(&kept).unwrap();
        assert_eq!(files.kept(), kept);
        assert!(Files::new(&root, "change/hours/window-2").kept() == Kept::default());
        files.forget();
        assert_eq!(files.kept(), Kept::default());
    }

    #[test]
    fn a_request_cannot_redirect_what_otalk_remembers() {
        let profile = tempfile::tempdir().unwrap();
        let outside = tempfile::tempdir().unwrap();
        let files = Files::new(&profile.path().canonicalize().unwrap(), "/../escape");
        assert_eq!(files.request.len(), 64);
        symlink(outside.path(), &files.folder).unwrap();
        assert!(files.keep(&Kept::default()).is_err());
        files.keep_shown(true);
        assert!(!files.shown());
        assert!(outside.path().read_dir().unwrap().next().is_none());
        fs::remove_file(&files.folder).unwrap();
        files.keep_shown(true);
        files.keep_share(0.6);
        assert!(files.shown());
        assert_eq!(files.share(), Some(0.6));
    }
}
