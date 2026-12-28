//! Release workload for tools/dev/otalk-burst. Both grants watch the same
//! temporary folder. Only the byte count view should change on a resize.

use std::{
    fs,
    io::{self, Write},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
        mpsc,
    },
    time::{Duration, Instant},
};

use anyhow::{Result, anyhow, ensure};
use otalk_lang::Inputs;
use otalk_providers::{API_VERSION, Approval, NativeHost, Principal, Projection, Request, files::Folder};
use otalk_runtime::Runtime;
use serde_json::{Value, json};

const SOURCE: &str = r#"app Sizes {
    needs Document read because "Show the combined size of these files."
    view {
        let docs = Document.all
        Text("{docs.count} files, {docs.sum(of: d => d.bytes)} bytes")
    }
}
kind Document { bytes: Int }"#;
const WAIT: Duration = Duration::from_secs(10);

fn report(row: Value) -> Result<()> {
    let mut out = io::stdout().lock();
    writeln!(out, "{row}")?;
    out.flush()?;
    Ok(())
}

fn render(vm: &mut Runtime) -> Result<String> {
    let view = vm.render(500., 200.)?;
    Ok(view.walk().find(|n| n.kind == "Text").ok_or_else(|| anyhow!("Missing byte count."))?.text().to_owned())
}

fn main() -> Result<()> {
    ensure!(!cfg!(debug_assertions), "Build the burst example in release mode.");
    let args: Vec<_> = std::env::args().skip(1).map(|s| s.parse::<usize>()).collect::<Result<_, _>>()?;
    let &[files, changed, samples] = args.as_slice() else { anyhow::bail!("Supply the file count, changes per burst and sample count.") };
    ensure!((1..=4096).contains(&files) && (1..=files).contains(&changed) && (1..=500).contains(&samples), "Invalid sample sizes.");
    let root = tempfile::tempdir()?;
    let paths: Vec<_> = (0..files).map(|n| root.path().join(format!("proof-{n:04}"))).collect();
    for path in &paths {
        fs::write(path, [0])?;
    }

    let program = Arc::new(otalk_lang::compile(Inputs { app: SOURCE, ..Default::default() }).map_err(|e| anyhow!(e.show()))?);
    let owner = Principal::for_program("sizes", &program);
    let request = || Request::new(&owner, WAIT);
    let watch = |field: &str| -> Result<_> {
        let grant = Approval { principal: owner.clone(), fields: Some(vec![field.into()]), expires: None, calls_per_minute: 20_000 };
        let mut folder = Folder::open(grant, root.path())?;
        let (wake, events) = mpsc::sync_channel(1);
        folder.watch(&request(), move || {
            let _ = wake.try_send(());
        })?;
        let start = Instant::now();
        folder.refresh(&request())?;
        let initial_us = start.elapsed().as_micros();
        let mut projection = Projection::new(API_VERSION, &owner)?;
        projection.attach(folder.grant())?;
        let count = Arc::new(AtomicUsize::new(0));
        let saved = count.clone();
        let subscription = projection.subscribe(move |_| {
            count.fetch_add(1, Ordering::Relaxed);
        })?;
        Ok((folder, events, saved, projection, initial_us, subscription))
    };
    let (mut sizes, visible, updates, projection, initial_us, _size_watch) = watch("bytes")?;
    let (mut names, hidden, unchanged, _names, _, _name_watch) = watch("name")?;
    let markers = tempfile::tempdir()?;
    let (sent, delivered) = mpsc::channel();
    let _markers = olo_watch::watch([markers.path().to_owned()], move |paths| {
        for child in paths.iter().skip(1) {
            let _ = sent.send(child.clone());
        }
    })
    .ok_or_else(|| anyhow!("Could not watch burst markers."))?;
    let host = NativeHost::new(&program, projection)?;
    let mut vm = Runtime::with_host(program, Box::new(host))?;
    vm.open()?;
    ensure!(render(&mut vm)? == format!("{files} files, {files} bytes"));
    let mut rows = Vec::new();
    for index in 0..samples {
        let mut sync_us = 0;
        let mut render_us = 0;
        let mut reads = 0;
        let mut renders = 0;
        let rescanned = Arc::new(AtomicUsize::new(0));
        let full = rescanned.clone();
        let request = request().with_progress(move |count| {
            if count == 1 {
                full.fetch_add(1, Ordering::Relaxed);
            }
        });
        let extra = 1 - index % 2;
        let expected = format!("{files} files, {} bytes", files + extra * changed);
        let start = Instant::now();
        for path in &paths[..changed] {
            fs::OpenOptions::new().write(true).open(path)?.set_len((1 + extra) as u64)?;
        }
        let write_us = start.elapsed().as_micros();
        // One wake can cover the whole burst. If the watcher splits it,
        // wait for each subsequent batch until the visible sum is exact.
        loop {
            visible.recv_timeout(WAIT.saturating_sub(start.elapsed()))?;
            reads += 1;
            let mark = Instant::now();
            sizes.sync(&request)?;
            sync_us += mark.elapsed().as_micros();
            if updates.swap(0, Ordering::Relaxed) == 0 {
                continue;
            }
            renders += 1;
            let mark = Instant::now();
            let actual = render(&mut vm)?;
            render_us += mark.elapsed().as_micros();
            if actual == expected {
                break;
            }
        }
        let total_us = start.elapsed().as_micros();
        hidden.recv_timeout(WAIT.saturating_sub(start.elapsed()))?;
        let mark = Instant::now();
        names.sync(&request)?;
        let names_us = mark.elapsed().as_micros();
        // A close can arrive after the modification. The first marker
        // can share that batch. Olo's watch thread finishes every callback
        // in the batch before it can receive the second marker.
        for turn in 0..2 {
            let marker = markers.path().join(format!("{index}-{turn}"));
            fs::create_dir(&marker)?;
            while delivered.recv_timeout(WAIT.saturating_sub(start.elapsed()))? != marker {}
        }
        let mut tail_syncs = 0;
        for (events, folder) in [(&visible, &mut sizes), (&hidden, &mut names)] {
            for () in events.try_iter() {
                folder.sync(&request)?;
                tail_syncs += 1;
            }
        }
        ensure!(updates.load(Ordering::Relaxed) == 0, "A late delivery changed the rendered byte count.");
        let unrelated = unchanged.swap(0, Ordering::Relaxed);
        rows.push(json!({
            "index":index,"write_us":write_us,"sync_us":sync_us,"render_us":render_us,"total_us":total_us,
            "syncs":reads,"renders":renders,"name_sync_us":names_us,"name_notifications":unrelated,
            "full_scans":rescanned.load(Ordering::Relaxed),"tail_syncs":tail_syncs
        }));
        ensure!(unrelated == 0, "The name-only projection changed on a size edit.");
    }
    report(json!({"files":files,"changed":changed,"initial_scan_us":initial_us,"rows":rows}))?;
    // The driver measures idle work after the last change. The watches
    // and both grants stay live while this thread waits on the pipe.
    let mut line = String::new();
    io::stdin().read_line(&mut line)?;
    ensure!(line.trim() == "stop", "Expected the driver to finish the idle sample.");
    ensure!(visible.try_recv().is_err() && hidden.try_recv().is_err(), "A watcher has an unprocessed event.");
    Ok(())
}
