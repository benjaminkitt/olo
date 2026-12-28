use std::{ffi::OsStr, path::Path};

use super::Registry;

pub(super) fn layer_name(name: &OsStr) -> bool {
    !name.as_encoded_bytes().starts_with(b".") && Path::new(name).extension().is_some_and(|e| e == "otalk")
}

impl Registry {
    /// Follow the layer files on the calling command thread.
    pub fn follow_layers(&self, app: &str, read: impl FnMut() -> anyhow::Result<()>) -> anyhow::Result<()> {
        let dir = std::path::absolute(self.app(app)?.join("layers"))?;
        olo_watch::follow_saves(dir, layer_name, read)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn only_visible_layer_names_trigger_checks() {
        for name in [".new.otalk", "notes.md", ".otalk", "old.otalk~"] {
            assert!(!layer_name(name.as_ref()));
        }
        assert!(layer_name("weekly-totals.otalk".as_ref()));
    }

    #[test]
    fn saves_during_the_first_read_and_a_replaced_folder_are_seen() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let reg = Registry::new(root.path());
        let layers = root.path().join("counter/layers");
        fs::create_dir_all(&layers)?;
        let mut reads = 0;
        let result = reg.follow_layers("counter", || {
            reads += 1;
            match reads {
                1 => {
                    fs::write(layers.join("new"), b"next")?;
                    fs::rename(layers.join("new"), layers.join("days.otalk"))?;
                }
                2 => {
                    fs::rename(&layers, root.path().join("old"))?;
                    fs::create_dir(&layers)?;
                }
                3 => fs::write(layers.join("days.otalk"), b"again")?,
                _ => anyhow::bail!("done"),
            }
            Ok(())
        });
        assert_eq!(result.unwrap_err().to_string(), "done");
        assert_eq!(reads, 4);
        Ok(())
    }
}
