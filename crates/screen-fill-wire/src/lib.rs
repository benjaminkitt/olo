//! The secret-free part of guarded fills, shared by the helper, compositor
//! and Armada. A report counts dispatched characters, including a prefix
//! when a later character was refused.

use serde::{Deserialize, Serialize};

pub const REFUSED_EXIT: i32 = 3;
pub const MAX_INPUT_BYTES: usize = 4096;
pub const CAPABILITY: &str = "olo-screen-fill-v2";

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Find {
    pub window: u64,
    pub role: Option<String>,
    pub name: Option<String>,
}

impl Find {
    pub fn parse(args: &[String]) -> Result<Self, Refusal> {
        let (mut window, mut role, mut name) = (None, None, None);
        let mut args = args.iter();
        while let Some(flag) = args.next() {
            let value = args.next().filter(|s| !s.starts_with("--") && !s.trim().is_empty()).ok_or(Refusal::FindRequired)?;
            match flag.as_str() {
                "--window" if window.is_none() => window = Some(value.parse().map_err(|_| Refusal::FindRequired)?),
                "--role" if role.is_none() => role = Some(value.clone()),
                "--name" if name.is_none() => name = Some(value.clone()),
                "--match" if role.is_none() && name.is_none() => {
                    let (r, n) = value.split_once(':').ok_or(Refusal::FindRequired)?;
                    role = Some(r.into());
                    name = Some(n.into());
                }
                _ => return Err(Refusal::FindRequired),
            }
        }
        let find = Self { window: window.ok_or(Refusal::FindRequired)?, role, name };
        find.validate()?;
        Ok(find)
    }

    pub fn validate(&self) -> Result<(), Refusal> {
        let labels = [self.role.as_deref(), self.name.as_deref()];
        if self.window == 0 || labels.iter().all(Option::is_none) || labels.into_iter().flatten().any(|s| s.trim().is_empty() || s.len() > 1024 || s.chars().any(char::is_control)) {
            return Err(Refusal::FindRequired);
        }
        Ok(())
    }
}

/// The labels a person sees before confirming. The guard comes from this
/// screen's compositor and can only be used with the same live focus.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Target {
    pub window: u64,
    pub title: String,
    pub role: String,
    pub name: String,
    pub guard: String,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Report {
    pub confirmed: usize,
    pub reason: Option<Refusal>,
    /// The name to try when a search missed and one editor has focus.
    /// The caller sees it. History and the audit log keep the reason alone.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focused_name: Option<String>,
}

impl Report {
    pub fn refused(reason: Refusal) -> Self {
        Self { reason: Some(reason), ..Self::default() }
    }
}

macro_rules! refusals {
    ($($(#[$attr:meta])* $reason:ident => $words:literal),+ $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
        #[serde(rename_all = "snake_case")]
        pub enum Refusal {
            $($(#[$attr])* $reason,)+
        }

        impl Refusal {
            pub fn words(self) -> &'static str {
                match self {
                    $(Self::$reason => $words,)+
                }
            }

            #[cfg(test)]
            const ALL: &'static [Self] = &[$(Self::$reason),+];
        }
    };
}

refusals! {
    FindRequired => "Give --window ID and a field to find with --name, --role or --match.",
    NoMatch => "No shown editable field matches.",
    NoFocusedField => "Focus an editable text field on the Agent Screen, then check again.",
    Ambiguous => "More than one field matches.",
    MultipleWindows => "Close the app’s other windows on the Agent Screen, then check again.",
    AccessibilityUnavailable => "The Agent Screen’s accessibility bus is unavailable. Restart the screen and try again.",
    WindowUnidentified => "Could not identify the focused window in the app’s accessibility tree. Reopen the window and check again.",
    FieldReadFailed => "Could not finish reading the app’s accessibility tree. Check the field again.",
    FieldNotFocused => "The matching field does not have the keyboard.",
    WindowNotFocused => "The chosen window does not have the keyboard.",
    FocusChanged => "The screen or keyboard focus changed. Check the field again.",
    KeyboardGrabbed => "Another input handler holds the keyboard.",
    PopupOpen => "Press Esc to close the pop-up, then fill again.",
    Locked => "The screen is locked.",
    NoTextInput => "The chosen window has no active Wayland text input.",
    Unsupported => "This host does not support guarded fills. Update Olo and Set Up Agent Screens again.",
    InvalidInput => "The fill needs valid text within its size limit.",
    DeliveryUnknown => "The screen stopped answering. The last character may have reached the window.",
    #[serde(other)]
    Unknown => "Check the focused field again.",
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{collections::HashMap, fs, path::Path};

    #[test]
    fn an_unknown_reason_still_refuses_the_fill() {
        let report: Report = serde_json::from_str(r#"{"confirmed":0,"reason":"window_became_read_only"}"#).unwrap();
        assert_eq!(report, Report::refused(Refusal::Unknown));
    }

    #[test]
    fn every_refusal_is_translated_in_each_catalog() {
        let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/words");
        let english = fs::read_to_string(dir.join("en.txt")).unwrap();
        for reason in Refusal::ALL {
            assert!(english.lines().any(|line| line == reason.words()), "en: missing {reason:?}");
        }
        for file in fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            if path.extension().and_then(|ext| ext.to_str()) != Some("txt") || path.ends_with("en.txt") {
                continue;
            }
            let text = fs::read_to_string(&path).unwrap();
            let translations: HashMap<_, _> = text.split("\n\n").filter_map(|block| block.split_once('\n')).collect();
            for reason in Refusal::ALL {
                let words = reason.words();
                assert!(translations.get(words).is_some_and(|translation| !translation.trim().is_empty() && translation.trim() != words), "{}: missing translation for {reason:?}", path.display());
            }
        }
    }
}
