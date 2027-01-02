//! The text and folder for a coding agent, checked before anyone can
//! start one. Rex and the OTalk apps use the same limits.

use std::path::{Component, PathBuf};

use unicode_properties::{GeneralCategoryGroup, UnicodeGeneralCategory as _};

const MAX_PROMPT: usize = 24 * 1024;

/// A request for a coding agent. Only the person can choose the agent
/// and send the prompt. The folder becomes its working directory.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Otalk {
    pub title: String,
    pub prompt: String,
    pub folder: PathBuf,
}

fn printable(c: char) -> bool {
    // Unicode's Other group includes terminal and bidirectional controls.
    c.general_category_group() != GeneralCategoryGroup::Other && !matches!(c, '\u{2028}' | '\u{2029}')
}

impl Otalk {
    /// Check the request without opening the folder.
    pub fn validate(&self) -> Result<(), String> {
        if !(1..=100).contains(&self.title.len()) || !self.title.chars().all(printable) {
            return Err("Use a one-line title of 1 to 100 bytes.".into());
        }
        if self.prompt.len() > MAX_PROMPT || !self.prompt.chars().all(|c| c == '\n' || printable(c)) {
            return Err("Use up to 24 KiB of plain text with line breaks for the otalk request.".into());
        }
        if !self.folder.is_absolute() || self.folder.components().any(|c| c == Component::ParentDir) || !self.folder.to_str().is_some_and(|path| path.chars().all(printable)) {
            return Err("Choose an absolute folder path without control characters or “..” components.".into());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::ffi::OsStringExt;

    fn draft() -> Otalk {
        Otalk { title: "Hours".into(), prompt: "Show “café” totals.\nKeep $HOME as text.".into(), folder: "/home/rae/Hours".into() }
    }

    #[test]
    fn a_request_holds_only_plain_text_and_an_absolute_folder() {
        let mut request = draft();
        request.title = "é".repeat(50);
        request.prompt = "\n".repeat(MAX_PROMPT);
        assert!(request.validate().is_ok());
        request.prompt.push('x');
        assert!(request.validate().is_err());
        request = draft();
        request.title = "é".repeat(51);
        assert!(request.validate().is_err());
        request.title.clear();
        assert!(request.validate().is_err());
        for control in ['\0', '\t', '\r', '\x1b', '\u{009b}', '\u{061c}', '\u{200e}', '\u{2028}', '\u{202e}', '\u{2066}', '\u{e0001}'] {
            assert!(Otalk { title: format!("A{control}"), ..draft() }.validate().is_err());
            assert!(Otalk { prompt: format!("A{control}"), ..draft() }.validate().is_err());
            assert!(Otalk { folder: format!("/tmp/{control}").into(), ..draft() }.validate().is_err());
        }
        for folder in ["relative", "/tmp/../Hours", "/tmp/\nHours"] {
            assert!(Otalk { folder: folder.into(), ..draft() }.validate().is_err());
        }
        let folder = std::ffi::OsString::from_vec(vec![b'/', 0xff]).into();
        assert!(Otalk { folder, ..draft() }.validate().is_err());
    }
}
