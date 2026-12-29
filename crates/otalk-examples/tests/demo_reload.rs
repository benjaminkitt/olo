use std::path::Path;
use std::sync::Arc;

use anyhow::Result;
use otalk_examples::demo;
use otalk_package::Package;
use otalk_runtime::{Host, Runtime};
use serde_json::{Value, json};

fn v1(id: &str) -> Result<Package> {
    Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("history").join(format!("{id}-v1")))
}

struct History(Vec<String>);

impl Host for History {
    fn isolated(&self) -> bool {
        true
    }

    fn kept(&mut self, name: &str, _: &str) -> Result<Option<Value>, String> {
        Ok((name == "history").then(|| json!(self.0)))
    }
}

fn calculator(package: &Package, newest: usize) -> Result<Runtime> {
    let history = History((1..=newest).rev().take(50).map(|n| format!("{n}+1")).collect());
    let program = Arc::new(package.effective(&[])?.compile(&[])?);
    Ok(Runtime::configured(program, Box::new(history), 0, 7, "UTC")?)
}

fn read(app: &mut Runtime, arrow: Option<&str>) -> Result<String> {
    if let Some(key) = arrow {
        app.key(key, true)?;
        app.key(key, false)?;
    }
    let frame = app.render(320., 320.)?;
    let entry = frame.walk().find(|n| n.key == "entry").unwrap();
    Ok(entry.text().to_owned())
}

#[test]
fn calculator_history_follows_the_expression_when_another_window_adds_a_result() -> Result<()> {
    let current = demo("calculator")?;
    for package in [v1("calculator")?, current.clone()] {
        let mut old = calculator(&package, 4)?;
        old.open()?;
        assert_eq!(read(&mut old, Some("Up"))?, "4+1");
        assert_eq!(read(&mut old, Some("Up"))?, "3+1");
        let saved = old.window_state();
        for transfer in [true, false] {
            for (key, want) in [("Up", "2+1"), ("Down", "4+1")] {
                let mut next = calculator(&current, 5)?;
                if transfer {
                    next.transfer_window(&old)?;
                } else {
                    next.restore_window(&saved)?;
                }
                assert_eq!(read(&mut next, None)?, "3+1");
                assert_eq!(read(&mut next, Some(key))?, want);
            }
        }
    }
    Ok(())
}

#[test]
fn expired_history_and_an_unsubmitted_expression_start_at_the_newest_result() -> Result<()> {
    let current = demo("calculator")?;
    for typed in [false, true] {
        let mut old = calculator(&v1("calculator")?, 1)?;
        old.open()?;
        if typed {
            let frame = old.render(320., 320.)?;
            let entry = frame.walk().find(|n| n.key == "entry").unwrap();
            old.invoke(entry.callbacks["change"], &[json!("31+1")])?;
        } else {
            assert_eq!(read(&mut old, Some("Up"))?, "1+1");
        }
        let mut next = calculator(&current, 51)?;
        next.restore_window(&old.window_state())?;
        assert_eq!(read(&mut next, None)?, if typed { "31+1" } else { "1+1" });
        assert_eq!(read(&mut next, Some("Up"))?, "51+1");
    }
    Ok(())
}

#[test]
fn screenshot_versions_read_reports_with_or_without_a_name_issue() -> Result<()> {
    let second = Package::open(Path::new(env!("CARGO_MANIFEST_DIR")).join("history/screenshot-v2"))?;
    for package in [v1("screenshot")?, second, demo("screenshot")?] {
        let mut app = Runtime::new(Arc::new(package.effective(&[])?.compile(&[])?))?;
        app.open()?;
        for (busy, filename) in [(true, "First"), (false, "Next")] {
            let mut report = json!({"filename":filename, "busy":busy, "loaded":false, "width":0, "height":0, "status":"", "saved":false, "recorded":false});
            if busy {
                report["nameIssue"] = "long".into();
            }
            let frame = app.render(720., 560.)?;
            let preview = frame.walk().find(|n| n.key == "preview").unwrap();
            app.invoke(preview.callbacks["change"], &[report.to_string().into()])?;
            let result = app.render(720., 560.)?;
            assert_eq!(app.state()["busy"], busy);
            assert_eq!(result.walk().find(|n| n.key == "filename").unwrap().text(), filename);
            assert_eq!(result.walk().any(|n| n.key == "long-name"), busy && package.manifest.version >= 2);
        }
    }
    Ok(())
}
