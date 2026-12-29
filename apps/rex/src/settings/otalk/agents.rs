//! The editor saves socket paths on this desktop. A saved choice must
//! survive an agent stopping while Rex is closed.

use super::{BTreeMap, Effect, Setting, SettingsModel, json, setting};
use std::{os::unix::fs::FileTypeExt, path::Path, sync::OnceLock};

pub(crate) const AGENT: &str = "client.setting.remote_hosts.ssh.agent";
pub(crate) const SOCKET: &str = "client.setting.remote_hosts.ssh.custom_path";
pub(crate) const PROVIDERS: [(&str, &str); 4] = [("1password", "1Password"), ("bitwarden", "Bitwarden"), ("yubikey_agent", "YubiKey Agent"), ("gpg_agent", "GnuPG Agent")];

pub(crate) fn label(token: &str) -> Option<&'static str> {
    PROVIDERS.iter().find_map(|&(key, name)| (key == token).then_some(name))
}

fn provider(token: &str) -> Result<&'static str, String> {
    label(token).ok_or_else(|| {
        if token == "secretive" {
            olo_kit::words::en("Secretive requires macOS. Choose another SSH agent.").to_owned()
        } else {
            olo_kit::words::en("That SSH agent is not available on this desktop.").to_owned()
        }
    })
}

fn check_path(token: &str, path: &str) -> Result<(), String> {
    let name = provider(token)?;
    if path.is_empty() {
        return Err(olo_kit::en!("Set the socket for {} in Preferences before choosing this agent.", name));
    }
    let path_setting = setting(SOCKET)?;
    path_setting.proposed(&path_setting.default_value(), &json!({"value":path}))?;
    Ok(())
}

// Only the settings worker checks a newly chosen path. A socket file can
// outlive its owner. The sign-in attempt reports whether the agent answered.
fn check_socket(token: &str, path: &str) -> Result<(), String> {
    let name = provider(token)?;
    match std::fs::metadata(path) {
        Ok(info) if info.file_type().is_socket() => Ok(()),
        Ok(_) => Err(olo_kit::en!("The path for {} doesn’t point to a socket.", name)),
        Err(_) => Err(olo_kit::en!("The socket for {} is unavailable. Check the path in Preferences.", name)),
    }
}

impl SettingsModel {
    pub(super) fn validate_agent(agent: &str, socket: &str, paths: &BTreeMap<String, String>) -> Result<(), String> {
        match agent {
            "system" => Ok(()),
            "custom" if Path::new(socket).is_absolute() => Ok(()),
            "custom" => Err("Set the custom socket path before choosing the custom SSH agent.".into()),
            _ => check_path(agent, paths.get(agent).map_or("", String::as_str)),
        }
    }

    pub(super) fn load_sockets(&mut self, paths: BTreeMap<String, String>) -> Result<(), String> {
        for (key, path) in &paths {
            check_path(key, path)?;
        }
        Self::validate_agent(self.text(AGENT), self.text(SOCKET), &paths)?;
        self.choices.agent_sockets = paths;
        Ok(())
    }

    pub(super) fn choose_agent(&self, token: &str) -> Result<(), String> {
        Self::validate_agent(token, self.text(SOCKET), &self.choices.agent_sockets)?;
        if let Some(path) = self.choices.agent_sockets.get(token) {
            check_socket(token, path)?;
        }
        Ok(())
    }

    pub fn ssh_agent(&self) -> (&str, Option<&Path>) {
        let agent = self.text(AGENT);
        let path = match agent {
            "system" | "custom" => self.text(SOCKET),
            // Loading, changing or reverting the choice validates this pair.
            token => &self.choices.agent_sockets[token],
        };
        (agent, (!path.is_empty()).then(|| Path::new(path)))
    }

    pub(crate) fn choices_for(&self, setting: &Setting) -> &'static [&'static str] {
        if setting.id != AGENT || self.choices.agent_sockets.is_empty() {
            return setting.choices();
        }
        // The public bridge returns static slices. Share one list for
        // each of the sixteen possible sets, without retaining any paths.
        const SETS: usize = 1 << PROVIDERS.len();
        static LISTS: [OnceLock<Vec<&'static str>>; SETS] = [const { OnceLock::new() }; SETS];
        let mut mask = 0usize;
        for (i, &(token, _)) in PROVIDERS.iter().enumerate() {
            if self.choices.agent_sockets.contains_key(token) {
                mask |= 1 << i;
            }
        }
        LISTS[mask].get_or_init(|| {
            let mut options = vec!["system"];
            options.extend(PROVIDERS.iter().enumerate().filter_map(|(i, &(token, _))| (mask & (1 << i) != 0).then_some(token)));
            options.push("custom");
            options
        })
    }

    pub(super) fn next_agent(&self, setting: &Setting) -> &'static str {
        let options = self.choices_for(setting);
        let at = options.iter().position(|&id| id == self.text(AGENT)).unwrap_or(0);
        let next = options[(at + 1) % options.len()];
        if options.len() > 2 && next == "custom" && self.text(SOCKET).is_empty() { "system" } else { next }
    }

    pub(crate) fn provider_socket(&self, token: &str) -> &str {
        self.choices.agent_sockets.get(token).map_or("", String::as_str)
    }

    pub(crate) fn socket_buttons(&self, token: Option<&str>) -> (bool, bool) {
        let now = &self.choices.agent_sockets;
        let old = &self.opened.agent_sockets;
        match token {
            Some(id) => (now.contains_key(id), now.get(id) != old.get(id)),
            None => (!now.is_empty(), now != old),
        }
    }

    pub(crate) fn save_socket(&mut self, token: &str, path: &str) -> Result<Effect, String> {
        if !path.is_empty() {
            check_path(token, path)?;
            check_socket(token, path)?;
        }
        self.set_socket(token, path)
    }

    pub(crate) fn reset_socket(&mut self, token: &str, revert: bool) -> Result<Effect, String> {
        let path = if revert { self.opened.agent_sockets.get(token).cloned().unwrap_or_default() } else { String::new() };
        self.set_socket(token, &path)
    }

    fn set_socket(&mut self, token: &str, path: &str) -> Result<Effect, String> {
        let name = provider(token)?;
        if path.is_empty() {
            if self.text(AGENT) == token {
                return Err(olo_kit::en!("Choose another SSH agent before removing the socket for {}.", name));
            }
            self.choices.agent_sockets.remove(token);
        } else {
            self.choices.agent_sockets.insert(token.to_owned(), path.to_owned());
        }
        Ok(Effect::Connection)
    }
}
