use std::{collections::BTreeSet, path::Path, sync::Arc};

use anyhow::{Context, Result};
use otalk_lang::{Inputs, compile};
use otalk_tools::{Client, Response, guide};

#[test]
fn the_client_and_the_guide_list_the_same_drawings() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let request = r#"{"version":1,"id":"names","op":"guide","topic":"icons"}"#;
    let reply: Response = serde_json::from_str(&Client::new(dir.path()).json(request))?;
    assert!(reply.ok, "{reply:?}");
    let text = guide("icons");
    assert_eq!(reply.result["topic"], "icons");
    assert_eq!(reply.result["text"], text);
    let (_, names) = text.split_once("## Standalone and desktop").context("Missing standalone icons")?;
    let (portable, extra) = names.split_once("## Additional desktop icons").unwrap_or((names, ""));
    let mut listed = BTreeSet::new();
    for (section, key) in [(portable, "standalone"), (extra, "desktop_extra")] {
        let names: Vec<_> = section.split('`').skip(1).step_by(2).collect();
        assert!(names.windows(2).all(|pair| pair[0] < pair[1]));
        assert_eq!(reply.result[key], serde_json::json!(names));
        for name in names {
            assert!(listed.insert(name.to_owned()), "Duplicate icon {name}");
        }
    }
    let directory = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../data/icons/svg");
    if directory.try_exists()? {
        let mut drawings = BTreeSet::new();
        for item in std::fs::read_dir(directory)? {
            let path = item?.path();
            if path.extension().is_some_and(|ext| ext == "svg") && path.is_file() {
                drawings.insert(path.file_stem().unwrap().to_str().unwrap().to_owned());
            }
        }
        assert_eq!(listed, drawings);
    } else {
        assert!(extra.is_empty());
    }
    assert!(guide("start").contains(request));
    assert!(guide("language").contains(&text));
    for topic in ["start", "views", "layout"] {
        assert!(guide(topic).contains("otalk guide icons"), "{topic}");
    }
    Ok(())
}

#[test]
fn the_icon_example_works_in_an_empty_preview() -> Result<()> {
    let text = guide("icons");
    let (_, fenced) = text.split_once("```otalk\n").context("Missing icon example")?;
    let (app, _) = fenced.split_once("```").context("Unclosed example")?;
    let program = compile(Inputs { app, ..Default::default() }).unwrap_or_else(|e| panic!("{}", e.show()));
    let shown = otalk_check::preview(Arc::new(program), &Default::default(), &[otalk_check::Step::Click { key: "sent".into() }])?;
    let sent = shown.view.walk().find(|n| n.key == "sent").context("Missing checkbox")?;
    assert_eq!(sent.props["on"], true);
    Ok(())
}
