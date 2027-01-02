//! Rex and Preferences agree on the socket by passing its opaque name.
//! No launch argument supplies a path. A scoped request never searches
//! for a different listener if its own client has gone away. Only a window
//! of one of the desktop's two clients can find the other one
//! ([`crate::open::endpoint`]).
//!
//! Every client answers at names of its own, made here, for the windows
//! it opens itself. The one that runs on the desktop answers at the
//! ordinary names too ([`crate::serving`]).

use std::{
    hash::{DefaultHasher, Hash, Hasher},
    path::{Path, PathBuf},
    sync::OnceLock,
};

const FLAG: &str = "--otalk-rex=";

/// Whose names to use. `Otalk` has the ID of one client's own names: an
/// OTalk client's, or the standalone one's ([`Profile::is_otalk`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum Profile {
    #[default]
    Desktop,
    Otalk(u64),
}

impl Profile {
    /// Preserve the socket names used by existing OTalk profiles.
    pub fn for_endpoint(profile: Option<&Path>, base: &Path) -> Self {
        let Some(profile) = profile else { return Self::Desktop };
        let mut hash = DefaultHasher::new();
        profile.hash(&mut hash);
        base.hash(&mut hash);
        Self::Otalk(hash.finish())
    }

    /// What the standalone client gives [`Self::for_endpoint`] for a
    /// profile. It has no profile folder, and no folder has this path.
    /// The display is in it because clients on two displays can share the
    /// manage socket's name.
    pub fn standalone() -> &'static Path {
        static STANDALONE: OnceLock<PathBuf> = OnceLock::new();
        STANDALONE.get_or_init(|| Path::new("olo-rex").join(crate::serving::display()))
    }

    /// Whether an OTalk client opened this Preferences window. The
    /// standalone client can be asked for by an ID too.
    pub fn is_otalk(self) -> bool {
        self != Self::Desktop && self != Self::for_endpoint(Some(Self::standalone()), &crate::socket_path())
    }

    pub fn endpoint(self, base: &Path) -> PathBuf {
        match self {
            Self::Desktop => base.to_owned(),
            Self::Otalk(id) => base.with_file_name(format!("rex-{id:016x}")),
        }
    }

    pub fn preferences_id(self, desktop: &str) -> String {
        match self {
            Self::Desktop => desktop.to_owned(),
            Self::Otalk(id) => format!("olo.prefs.rex.{id:016x}"),
        }
    }

    /// Older Preferences builds do not recognize the scoped panel name.
    /// They cannot offer a host action on the desktop client's behalf.
    pub fn preferences_args(self, panel: &str, tab: Option<&str>) -> Vec<String> {
        let name = match (self, panel) {
            (Self::Otalk(id), "rex") => format!("{FLAG}{id:016x}"),
            _ => panel.to_owned(),
        };
        let mut args = vec![name];
        if let Some(tab) = tab {
            args.extend(["--tab".to_owned(), tab.to_owned()]);
        }
        args
    }

    /// Decode the panel before choosing which instance should receive it.
    /// Validate again in that instance to keep forwarded launches scoped.
    pub fn preferences_request(args: &[String]) -> Result<(Self, Vec<String>), &'static str> {
        const INVALID: &str = "Invalid OTalk Rex profile.";
        let Some(value) = args.first().and_then(|first| first.strip_prefix(FLAG)) else {
            if args.iter().any(|s| s.starts_with("--otalk-rex")) {
                return Err(INVALID);
            }
            return Ok((Self::Desktop, args.to_vec()));
        };
        if value.len() != 16 || !value.bytes().all(|c| c.is_ascii_digit() || (b'a'..=b'f').contains(&c)) {
            return Err(INVALID);
        }
        let profile = Self::Otalk(u64::from_str_radix(value, 16).map_err(|_| INVALID)?);
        let tab = match &args[1..] {
            [] => None,
            [flag, tab] if flag == "--tab" && !tab.is_empty() && tab.len() <= 4096 && !tab.chars().any(char::is_control) && !tab.starts_with("--") => Some(tab.as_str()),
            _ => return Err(INVALID),
        };
        Ok((profile, Self::Desktop.preferences_args("rex", tab)))
    }
}

/// Always give a host link a final section. Otherwise a saved ID ending
/// in “:account” or “:server” could select a tool on a different host.
pub fn host_tab(key: &str, tab: Option<&str>) -> String {
    format!("host:{key}:{}", tab.unwrap_or("connection"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Ask, Client, Page, Tell};
    use std::{
        io::{BufRead as _, BufReader, Write as _},
        os::unix::net::UnixListener,
        sync::mpsc,
        time::Duration,
    };

    #[test]
    fn concurrent_rex_profiles_keep_setup_and_account_requests_on_their_own_sockets() {
        let root = tempfile::Builder::new().prefix("rex-pages-").tempdir_in("/var/tmp").unwrap();
        let base = root.path().join("standalone.sock");
        let profiles = [None, Some(Path::new("/private/one")), Some(Path::new("/private/two"))].map(|dir| Profile::for_endpoint(dir, &base));
        let listeners = profiles.map(|profile| UnixListener::bind(profile.endpoint(&base)).unwrap());
        for (i, profile) in profiles.into_iter().enumerate() {
            for (tab, page) in [("add-host", Page::Setup), ("host:team:work:account", Page::Account), ("repos", Page::Repos)] {
                let command = profile.preferences_args("rex", Some(tab));
                let (arrived, panel) = Profile::preferences_request(&command).unwrap();
                assert_eq!(panel, ["rex", "--tab", tab]);
                assert_eq!(arrived.preferences_id("olo.preferences"), profile.preferences_id("olo.preferences"));
                // (Deskbar and tab groups know an OTalk client's own by its ID.)
                assert_eq!(olo_xdg::apps::is_rex_preferences(&arrived.preferences_id("olo.preferences")), i > 0);
                let (send, receive) = mpsc::channel();
                let client = Client::connect_at(
                    &arrived.endpoint(&base),
                    move |message| {
                        let _ = send.send(message);
                    },
                    || {},
                )
                .unwrap();
                let listener = &listeners[i];
                listener.set_nonblocking(true).unwrap();
                let (mut peer, _) = listener.accept().expect("the launch should reach its own Rex");
                peer.set_read_timeout(Some(Duration::from_secs(2))).unwrap();
                peer.write_all(b"{\"hello\":{\"protocol\":5,\"version\":\"fixture\"}}\n").unwrap();
                assert!(matches!(receive.recv_timeout(Duration::from_secs(2)).unwrap(), Tell::Hello { protocol: 5, .. }));
                assert!(client.say(&Ask::Show(vec![page])));
                let mut ask = String::new();
                BufReader::new(peer).read_line(&mut ask).unwrap();
                assert_eq!(serde_json::from_str::<Ask>(&ask).unwrap(), Ask::Show(vec![page]));
            }
        }
        std::fs::remove_file(profiles[1].endpoint(&base)).unwrap();
        assert!(Client::connect_at(&profiles[1].endpoint(&base), |_| {}, || {}).is_none());
        assert_eq!(listeners[0].accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
        assert_eq!(listeners[2].accept().unwrap_err().kind(), std::io::ErrorKind::WouldBlock);
    }

    /// A Preferences window says whose it is, and which client to reopen.
    #[test]
    fn a_standalone_clients_own_preferences_arent_an_otalk_clients() {
        let opened_by = |profile| Profile::preferences_request(&Profile::for_endpoint(profile, &crate::socket_path()).preferences_args("rex", None)).unwrap().0;
        assert!(opened_by(Some(Path::new("/private/one"))).is_otalk());
        let standalone = opened_by(Some(Profile::standalone()));
        assert!(!standalone.is_otalk() && standalone != Profile::Desktop);
        assert!(!opened_by(None).is_otalk());
    }

    #[test]
    fn malformed_profile_launches_never_become_desktop_requests() {
        for bad in [
            vec!["--otalk-rex"],
            vec!["--otalk-rex="],
            vec!["--otalk-rex=../../../manager"],
            vec!["--otalk-rex=0000000000000000", "rex"],
            vec!["rex", "--otalk-rex=123456789abcdef0"],
            vec!["--otalk-rex=123456789abcdef0", "--tab", "--otalk-rex=0123456789abcdef"],
        ] {
            assert!(Profile::preferences_request(&bad.into_iter().map(str::to_owned).collect::<Vec<_>>()).is_err());
        }
        let profile = Profile::Otalk(5);
        assert_eq!(profile.preferences_args("keyboard", Some("Shortcuts")), ["keyboard", "--tab", "Shortcuts"]);
        assert_ne!(profile.preferences_id("olo.preferences"), Profile::Otalk(6).preferences_id("olo.preferences"));
    }
}
