use std::{fs, io::Read, os::unix::fs::PermissionsExt, path::Path, sync::mpsc, time::Duration};

use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use olo_kit::{
    MouseButton, View, WindowOptions, agent,
    files::Identity,
    lint::{self, DRAWN_GUARD, drawn},
    point, px,
};

use super::{
    Clip, Workspace, capture, document_api,
    mix::Mix,
    project,
    timeline::{Channels, Document, Effect, Placement},
};

fn stereo(path: &Path) {
    let spec = WavSpec { channels: 2, sample_rate: 44_100, bits_per_sample: 24, sample_format: SampleFormat::Int };
    let mut wav = WavWriter::create(path, spec).unwrap();
    for i in 0..400i32 {
        for sample in [i * 10_001, -i * 10_001] {
            wav.write_sample(sample).unwrap();
        }
    }
    wav.finalize().unwrap();
}

#[test]
fn an_opus_file_in_the_library_opens_as_editable_audio() {
    use olo_video::opus::{FRAME, OggOpus, PRE_SKIP, RATE};

    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let folder = dir.path().to_owned();
    // A brief pulse with room for the encoder delay in the last packet.
    let mut samples = [0.0; 4 * FRAME - PRE_SKIP as usize];
    samples[FRAME..FRAME + 96].fill(0.5);
    let mut opus = OggOpus::new(fs::File::create(folder.join("pulse.opus")).unwrap(), 24_000).unwrap();
    opus.push(&samples).unwrap();
    opus.finish().unwrap();

    let window = olo_kit::open_window(WindowOptions::new("Sound Recorder", 895., 570.), move |cx| {
        let mut editor = Workspace::new(cx);
        editor.configure("linear:library", cx);
        editor.refresh_library(folder, cx);
        editor
    });
    lint::until_drawn(&window, "the scanned recordings", |w, _| w.idle());
    let row = drawn(&window, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Row" && n.name.as_deref().is_some_and(|s| s.starts_with("pulse.opus")))).expect("Opus recording in Library");
    let at = point(px(row.x + row.width / 2.), px(row.y + row.height / 2.));
    drawn(&window, move |cx| cx.headless_click(at)).recv_timeout(DRAWN_GUARD).unwrap();
    assert!(drawn(&window, |cx| cx.command("open-recording")));
    lint::until_drawn(&window, "the opened Opus recording", |w, _| w.idle());
    let input = drawn(&window, |cx| {
        cx.update_main_view(|w: &mut Workspace, _| {
            let doc = w.doc.as_ref().expect("the library recording opened");
            Mix::of(doc).input(doc.edit.frames.clone())
        })
        .unwrap()
    });
    window.close();
    let pcm = WavReader::new(input.open().unwrap().0).unwrap();
    assert_eq!((pcm.spec().channels, pcm.spec().sample_rate), (1, RATE));
    assert!(pcm.into_samples::<f32>().any(|sample| sample.unwrap().abs() > 0.01), "the pulse was lost");
}

#[test]
fn a_backward_drag_previews_and_saves_the_same_stereo_frames() {
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("take.wav");
    let saved = dir.path().join("cut.wav");
    stereo(&path);
    let window = olo_kit::open_window(WindowOptions::new("Sound Recorder", 620., 300.), move |cx| {
        let mut editor = Workspace::new(cx);
        editor.open_files(vec![path], cx);
        editor
    });
    lint::until_drawn(&window, "the opened WAV", |w, _| w.idle());
    let image = drawn(&window, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image")).expect("waveform");
    for (down, share) in [(true, 0.75), (false, 0.25)] {
        let at = point(px(image.x + share * image.width), px(image.y + image.height / 2.));
        drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    let (preview, mix, frames) = drawn(&window, |cx| {
        cx.update_main_view(|w: &mut Workspace, cx| {
            let doc = w.doc.as_ref()?;
            let preview = Mix::of(doc).input(doc.edit.playback());
            w.command("trim", cx);
            let doc = w.doc.as_ref()?;
            Some((preview, Mix::of(doc), doc.edit.frames.clone()))
        })
        .flatten()
    })
    .unwrap();
    super::files::export(&mix, frames, &saved, None, &mut |_, _| Ok(()), &std::sync::atomic::AtomicBool::new(false)).unwrap();
    let restored = WavReader::open(&saved).unwrap();
    assert_eq!((restored.spec().channels, restored.spec().sample_rate, restored.spec().bits_per_sample), (2, 44_100, 24));
    let expected = (100..300i32).flat_map(|i| [i * 10_001, -i * 10_001]).collect::<Vec<_>>();
    assert_eq!(restored.into_samples::<i32>().collect::<hound::Result<Vec<_>>>().unwrap(), expected);
    let mut bytes = Vec::new();
    preview.open().unwrap().0.read_to_end(&mut bytes).unwrap();
    assert_eq!(bytes, fs::read(&saved).unwrap());
    assert!(drawn(&window, |cx| cx.update_main_view(|w: &mut Workspace, cx| { w.command("undo", cx) && !w.session_blocked(cx) && w.command("redo", cx) && w.session_blocked(cx) }).unwrap_or(false)));
    window.close();
}

#[test]
fn a_cancelled_save_or_a_replaced_destination_leaves_the_existing_file_alone() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("source.wav");
    let dest = dir.path().join("take.wav");
    stereo(&path);
    fs::write(&dest, b"old take").unwrap();
    let asked = Identity::at(&dest).unwrap();
    let clip = Clip::open(&path, |_, _| Ok(())).unwrap();
    let take = clip.take;
    let stop = std::sync::atomic::AtomicBool::new(false);
    assert!(take.save(0..100, &dest, asked, &stop, |done, _| if done > 0 { Err("cancel".into()) } else { Ok(()) }).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"old take");

    // Stop can arrive after the last block but before the rename.
    let mut cancel = |done, total| {
        if done == total {
            stop.store(true, std::sync::atomic::Ordering::Release);
        }
        Ok(())
    };
    assert!(super::files::export(&Mix::of(&doc(&path)), 0..100, &dest, asked, &mut cancel, &stop).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"old take");
    fs::write(&dest, b"another take").unwrap();
    stop.store(false, std::sync::atomic::Ordering::Release);
    assert!(take.save(0..100, &dest, asked, &stop, |_, _| Ok(())).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"another take");
    assert_eq!(fs::read_dir(dir.path()).unwrap().count(), 2);
}

#[test]
fn a_read_only_take_survives_replacement_in_a_writable_folder() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("take.wav");
    stereo(&path);
    let clip = Clip::open(&path, |_, _| Ok(())).unwrap();
    let asked = Identity::at(&path).unwrap();
    let original = fs::read(&path).unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let protect = || fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(
        clip.take
            .save(0..100, &path, asked, &stop, |done, total| {
                if done == total {
                    protect();
                }
                Ok(())
            })
            .is_err()
    );
    assert!(clip.take.save(0..100, &path, asked, &stop, |_, _| Ok(())).is_err());
    assert_eq!(fs::read(&path).unwrap(), original);
}

#[test]
fn stop_and_input_loss_close_the_stream_and_leave_a_recoverable_take() {
    let guard = Duration::from_secs(8);
    for unplug in [false, true] {
        let (opened, input) = mpsc::channel();
        let (stream, released) = mpsc::channel::<()>();
        let (shown, shown_rx) = mpsc::channel();
        let (done, done_rx) = mpsc::channel();
        let capture = capture::start_with(
            capture::Setup::default(),
            move |_, input| {
                opened.send(input).unwrap();
                Ok((
                    move |_| {
                        let _keep = &stream;
                        Ok(())
                    },
                    None,
                ))
            },
            move || shown.send(()).unwrap(),
            move |result| done.send(result).unwrap(),
        )
        .unwrap();
        let input = input.recv_timeout(guard).expect("opening the sample source");
        input.samples(&[0., -1.25, 0.5, 1.25, -0.25, 0.]);
        shown_rx.recv_timeout(guard).expect("the first live waveform");
        let live = capture.preview().unwrap();
        assert!(capture.levels().clipped[0]);
        capture.reset_clip();
        assert!(!capture.levels().clipped[0]);
        if unplug {
            input.lost("Disconnected".into());
        } else {
            capture.request();
        }
        let result = done_rx.recv_timeout(guard).expect("finishing the take");
        assert_eq!(released.try_recv(), Err(mpsc::TryRecvError::Disconnected));
        assert_eq!(result.error.is_some(), unplug);
        let clip = result.clip.unwrap();
        assert_eq!(clip.waveform.frames, live.waveform.frames);
        let restored = Clip::restore(&live.take.handoff(), |_, _| if unplug { Err(String::new()) } else { Ok(()) }).unwrap();
        let (reader, _) = restored.take.input(0..restored.waveform.frames).open().unwrap();
        let wav = WavReader::new(reader).unwrap();
        assert_eq!((wav.spec().channels, wav.spec().sample_rate), (1, 48_000));
        assert_eq!(wav.into_samples::<i16>().collect::<hound::Result<Vec<_>>>().unwrap(), [0, i16::MIN, 16_384, i16::MAX, -8_192, 0]);
    }
}

#[test]
fn paused_input_is_silent_and_resuming_uses_the_new_gain() {
    let timeout = Duration::from_secs(5);
    let (opened, input) = mpsc::channel();
    let (ack, events) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let (notice, preview) = mpsc::channel();
    let stop = capture::start_with(
        capture::Setup { stereo: true, ..Default::default() },
        move |_, input| {
            opened.send(input).unwrap();
            Ok((
                move |on| {
                    ack.send(on).unwrap();
                    Ok(())
                },
                None,
            ))
        },
        move || notice.send(()).unwrap(),
        move |done| finished.send(done).unwrap(),
    )
    .unwrap();
    let input = input.recv_timeout(timeout).unwrap();
    input.samples(&[0.125, -0.125]);
    preview.recv_timeout(timeout).unwrap();
    assert_eq!(stop.preview().unwrap().waveform.frames, 1);
    // This overloaded frame falls between meter updates. Pausing must
    // leave the right channel's warning visible until the user clears it.
    input.samples(&[0., -1.25]);
    assert!(stop.pause(true));
    assert!(events.recv_timeout(timeout).unwrap());
    preview.recv_timeout(timeout).unwrap();
    stop.preview();
    assert!(stop.levels().paused);
    assert_eq!(stop.levels().peak, [0., 0.]);
    assert_eq!(stop.levels().clipped, [false, true]);
    stop.reset_clip();
    assert_eq!(stop.levels().clipped, [false, false]);
    input.samples(&[0.75, -0.75]);
    stop.set_gain(-6);
    assert!(stop.pause(false));
    assert!(!events.recv_timeout(timeout).unwrap());
    input.samples(&[0.5, 0.25]);
    input.lost("End of test stream".into());
    let clip = result.recv_timeout(timeout).unwrap().clip.unwrap();
    assert_eq!(clip.waveform.frames, 3);
    let samples = WavReader::new(clip.take.input(0..3).open().unwrap().0).unwrap().into_samples::<i16>().collect::<hound::Result<Vec<_>>>().unwrap();
    assert_eq!(samples, [4096, -4096, 0, i16::MIN, 8211, 4106]);
}

#[test]
fn stopping_during_device_discovery_opens_neither_microphone_nor_monitor() {
    let timeout = Duration::from_secs(5);
    let (listing, waiting) = mpsc::channel();
    let (resume, go) = mpsc::channel();
    let (opened, events) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let setup = capture::Setup { headphones: Some("headset".into()), ..Default::default() };
    let stop = capture::start_with(
        setup.clone(),
        move |start, input| {
            capture::connect(
                setup,
                start,
                input,
                || {
                    listing.send(()).unwrap();
                    go.recv_timeout(timeout).unwrap();
                    Ok(capture::Devices { inputs: vec![], outputs: vec![("Headset".into(), "headset".into())] })
                },
                |_, _, _, _| {
                    opened.send("microphone").unwrap();
                    Ok(|_| Ok(()))
                },
                |_, _, _| {
                    opened.send("monitor").unwrap();
                    Ok(Box::new(|_| {}))
                },
            )
        },
        || {},
        move |done| finished.send(done).unwrap(),
    )
    .unwrap();
    waiting.recv_timeout(timeout).unwrap();
    stop.request();
    resume.send(()).unwrap();
    let done = result.recv_timeout(timeout).unwrap();
    assert!(done.clip.is_none() && done.error.is_none());
    assert_eq!(events.recv_timeout(timeout), Err(mpsc::RecvTimeoutError::Disconnected));
}

fn doc(path: &Path) -> Document {
    Document::new(Clip::open(path, |_, _| Ok(())).unwrap(), Some(path.to_owned()))
}

fn mixdown(d: &Document) -> Vec<[f32; 2]> {
    let mut out = vec![];
    Mix::of(d)
        .walk(d.edit.frames.clone(), |_, frames| {
            out.extend_from_slice(frames);
            Ok(())
        })
        .unwrap();
    out
}

#[test]
fn joining_boosted_clips_keeps_the_mix_and_undo_after_reopening() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = folder.path().join("original.wav");
    stereo(&source);
    let mut d = doc(&source);
    assert!(d.effect("Apply gain", Some(Effect::Gain(12.))));
    assert!(d.change("Track volume", |scene, i| scene.tracks[i].gain = -12));
    d.seek(200, false);
    assert!(d.edit("split"));
    d.seek(360, false);
    d.seek(80, true);
    let before = mixdown(&d);
    assert!(before[300][0] > 0.35);
    let joined = Mix::isolated(&d).join(d.target(), |_, _| Ok(())).unwrap();
    d.add(joined, String::new(), Placement::Join).unwrap();
    let project = folder.path().join("joined.olorec");
    project::write(&d, &mut fs::File::create(&project).unwrap(), |_, _| Ok(())).unwrap();
    fs::remove_file(source).unwrap();
    let mut reopened = project::open(&project, |_, _| Ok(())).unwrap();
    assert_eq!(mixdown(&reopened)[300], before[300], "Join clipped the signal before applying the track fader");
    assert!(mixdown(&reopened) == before);
    assert!(reopened.edit("undo"));
    assert_eq!(reopened.edit.selection(), 80..360);
    assert!(reopened.dirty() && mixdown(&reopened) == before);
    assert!(reopened.edit("redo"));
    assert!(!reopened.dirty() && mixdown(&reopened) == before);
}

#[test]
fn a_boosted_join_exports_the_playback_samples_but_keeps_project_headroom() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = folder.path().join("original.wav");
    stereo(&source);
    let mut d = doc(&source);
    assert!(d.effect("Apply gain", Some(Effect::Gain(12.))));
    d.seek(200, false);
    assert!(d.edit("split"));
    d.seek(0, false);
    d.seek(400, true);
    let span = d.target();
    let compare = |d: &Document, name: &str| {
        let path = folder.path().join(name);
        let live = Mix::live(d).0.playback(span.clone()).open().unwrap().0;
        let preview = WavReader::new(live).unwrap().into_samples::<f32>().take(2 * span.len()).collect::<hound::Result<Vec<_>>>().unwrap();
        super::files::export(&Mix::of(d), span.clone(), &path, None, &mut |_, _| Ok(()), &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let saved = WavReader::open(path).unwrap().into_samples::<f32>().collect::<hound::Result<Vec<_>>>().unwrap();
        assert_eq!(preview[600..602], [1., -1.]);
        assert_eq!(saved[600..602], preview[600..602], "{name} exceeded the playback level");
        assert!(saved == preview);
        saved
    };
    let expected = compare(&d, "before.wav");
    let clip = Mix::isolated(&d).join(span.clone(), |_, _| Ok(())).unwrap();
    d.add(clip, String::new(), Placement::Join).unwrap();
    assert!(compare(&d, "joined.wav") == expected);
    let project = folder.path().join("joined.olorec");
    project::write(&d, &mut fs::File::create(&project).unwrap(), |_, _| Ok(())).unwrap();
    let reopened = project::open(&project, |_, _| Ok(())).unwrap();
    assert!(mixdown(&reopened)[300][0] > 1., "The project lost its pre-fader headroom");
    assert!(compare(&reopened, "reopened.wav") == expected);
}

#[test]
fn exporting_a_long_float_take_limits_only_the_selected_mono_samples() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = folder.path().join("mono.wav");
    let spec = WavSpec { channels: 1, sample_rate: 44_100, bits_per_sample: 32, sample_format: SampleFormat::Float };
    let mut writer = WavWriter::create(&source, spec).unwrap();
    // The samples outside this selection share waveform bins with its
    // endpoints. Neither should turn a clean mono excerpt into stereo.
    let mut samples = vec![0.125_f32; 65_538];
    samples[0] = 1.5;
    samples[1] = -1.;
    samples[65_536] = 1.;
    samples[65_537] = -1.5;
    for &sample in &samples {
        writer.write_sample(sample).unwrap();
    }
    writer.finalize().unwrap();
    let mix = Mix::of(&doc(&source));
    for (name, span) in [("excerpt.wav", 1..65_537), ("full.wav", 0..65_538)] {
        let path = folder.path().join(name);
        super::files::export(&mix, span.clone(), &path, None, &mut |_, _| Ok(()), &std::sync::atomic::AtomicBool::new(false)).unwrap();
        let reader = WavReader::open(path).unwrap();
        assert_eq!(reader.spec(), spec);
        let output = reader.into_samples::<f32>().collect::<hound::Result<Vec<_>>>().unwrap();
        assert_eq!(output.len(), span.len());
        assert!(output.iter().zip(&samples[span]).all(|(actual, expected)| actual.to_bits() == expected.clamp(-1., 1.).to_bits()));
    }
}

#[test]
fn a_full_length_mix_can_reopen_and_an_oversized_export_keeps_the_previous_file() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("session.wav");
    stereo(&path);
    let mut d = doc(&path);
    // Put a short clip at the last frame a 256 MiB mono take can fill.
    // Stop after reading the first block of the rendered stereo WAV.
    let frames = (256 << 20) / 2;
    let position = frames - d.scene.end();
    assert!(d.move_clip(0, 0, position));
    let (reader, size) = Mix::of(&d).input(0..frames).open().unwrap();
    assert!(size > 1 << 30);
    let mut read = 0;
    let result = Clip::read(reader, |at, total| {
        assert_eq!(total, frames);
        read = at;
        Err(String::new())
    });
    assert!(result.is_err() && read > 0 && read < frames);

    assert!(d.move_clip(position, 0, position + 1));
    let destination = dir.path().join("mix.wav");
    fs::write(&destination, b"previous mix").unwrap();
    let stop = std::sync::atomic::AtomicBool::new(false);
    let mut progress = |_, _| -> Result<(), String> { panic!("started writing a mix that could not reopen") };
    assert!(super::files::export(&Mix::of(&d), 0..d.scene.end(), &destination, Identity::at(&destination).unwrap(), &mut progress, &stop).is_err());
    assert_eq!(fs::read(destination).unwrap(), b"previous mix");
}

#[test]
fn stop_after_the_last_block_keeps_a_trim_but_acknowledges_a_published_save() {
    let _lint = lint::Lint::new();
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let source = folder.path().join("take.wav");
    stereo(&source);
    let project = folder.path().join("take.olorec");
    project::write(&doc(&source), &mut fs::File::create(&project).unwrap(), |_, _| Ok(())).unwrap();
    let mut d = project::open(&project, |_, _| Ok(())).unwrap();
    let original = d.opened;
    d.seek(350, false);
    d.seek(50, true);
    assert!(d.edit("trim"));
    let expected = mixdown(&d);
    let reopen = project.clone();
    let window = olo_kit::open_window(WindowOptions::new("Sound Recorder", 620., 300.), move |cx| {
        let mut w = Workspace::new(cx);
        w.loaded(d, cx);
        let stop = cx.doer();
        w.file_task(
            super::Operation::Open,
            cx,
            move |progress, _| {
                let opened = project::open(&reopen, progress)?;
                // Deliver Stop just ahead of the completed worker result.
                stop.run(|w, cx| {
                    w.command("stop", cx);
                });
                Ok(opened)
            },
            Workspace::loaded,
        );
        w
    });
    lint::until_drawn(&window, "cancelled open", |w, _| w.idle());
    let current = || drawn(&window, |cx| cx.update_main_view(|w: &mut Workspace, _| w.doc.clone().unwrap()).unwrap());
    let edited = current();
    assert!(edited.dirty(), "Stop let Open replace the unsaved edit");
    assert!(mixdown(&edited) == expected);

    // A Stop queued after the rename cannot undo the write. Hold the
    // test window's completion dispatch until the filesystem reports it.
    let (published, renamed) = mpsc::channel();
    let target = project.clone();
    let _watch = olo_kit::watch::watch([target.clone()], move |_| {
        if Identity::at(&target).ok().flatten().is_some_and(|id| Some(id) != original) {
            let _ = published.send(());
        }
    })
    .unwrap();
    drawn(&window, move |cx| {
        cx.update_main_view(|w: &mut Workspace, cx| {
            assert!(w.command("save", cx));
            renamed.recv_timeout(Duration::from_secs(5)).expect("the saved project to replace the original");
            assert!(w.command("stop", cx));
        })
        .unwrap();
    });
    lint::until_drawn(&window, "published project", |w, _| w.idle());
    let saved = current();
    let disk = project::open(&project, |_, _| Ok(())).unwrap();
    assert!(!saved.dirty());
    assert_eq!(saved.opened, disk.opened);
    assert!(mixdown(&disk) == expected);
    window.close();
}

#[test]
fn project_keeps_stereo_edits_cues_and_history_across_a_private_recovery() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join("raw.wav");
    stereo(&path);
    let mut d = doc(&path);
    d.seek(80, false);
    d.add(Clip::open(&path, |_, _| Ok(())).unwrap(), "Second track".into(), Placement::Track).unwrap();
    d.edit("solo");
    d.effect("Swap", Some(Effect::Channels(Channels::Swap)));
    d.seek(220, false);
    d.edit("marker");
    d.edit("split");
    assert!(d.edit("undo"));
    let rendered = mixdown(&d);
    assert_eq!(rendered.len(), 480);
    assert!(rendered[..80].iter().all(|s| *s == [0.; 2]));
    assert_eq!(rendered[180], [-1_000_100. / 8_388_608., 1_000_100. / 8_388_608.]);
    fs::set_permissions(folder.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let mut saved = vec![];
    project::write(&d, &mut saved, |_, _| Ok(())).unwrap();
    let reopened = project::read(saved.as_slice(), |_, _| Ok(())).unwrap();
    assert_eq!(mixdown(&reopened), rendered);
    assert_eq!(project::backup(folder.path(), None, &d)["version"], 2);
    fs::remove_file(&path).unwrap();
    drop(d);
    let mut recovered = project::recover(folder.path(), |_, _| Ok(())).unwrap();
    assert!(recovered.dirty() && recovered.path.is_none());
    assert_eq!(mixdown(&recovered), rendered);
    assert_eq!(recovered.scene.markers[0].at, 220);
    assert!(recovered.edit("redo"));
    assert_eq!(recovered.selected().parts.len(), 2);
    let path = folder.path().join(project::RECOVERY);
    assert!(project::read(fs::File::open(&path).unwrap(), |_, _| Ok(())).is_err());
    let (pixels, w, h, _) = super::preview(&saved, 64).unwrap();
    assert_eq!(pixels.len(), (w * h * 4) as usize);
    saved.pop();
    assert!(project::read(&saved[..], |_, _| Ok(())).is_err());
    fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
    assert!(project::recover(folder.path(), |_, _| Ok(())).is_err());
    let other = folder.path().join("unrelated.olorec");
    fs::rename(&path, &other).unwrap();
    std::os::unix::fs::symlink(&other, &path).unwrap();
    assert!(project::recover(folder.path(), |_, _| Ok(())).is_err());
}

#[test]
fn split_fades_survive_cuts_and_clip_moves_without_overwriting_other_audio() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join("raw.wav");
    stereo(&path);
    let mut d = doc(&path);
    d.edit("select-all");
    d.edit("fade-out");
    let before = mixdown(&d);
    d.seek(160, false);
    d.edit("split");
    assert_eq!(mixdown(&d), before);
    assert!(!d.move_clip(160, 0, 140));
    assert!(d.move_clip(160, 0, 200));
    let after = mixdown(&d);
    assert_eq!(&after[200..], &before[160..]);
    assert!(after[160..200].iter().all(|v| *v == [0.; 2]));
    d.seek(160, false);
    d.seek(200, true);
    d.edit("delete");
    assert_eq!(mixdown(&d), before);
}

#[test]
fn processing_and_clipboard_bounce_span_audio_blocks_and_reject_cancelled_work() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join("gaps.wav");
    let mut w = WavWriter::create(&path, WavSpec { channels: 1, sample_rate: 8000, bits_per_sample: 16, sample_format: SampleFormat::Int }).unwrap();
    for i in 0..9000 {
        w.write_sample(if (2000..7000).contains(&i) { 0i16 } else { 8192 }).unwrap();
    }
    w.finalize().unwrap();
    let mut d = doc(&path);
    let mix = Mix::isolated(&d);
    let span = d.edit.frames.clone();
    assert_eq!(mix.silences(span.clone(), -48, 500, |_, _| Ok(())).unwrap(), vec![2160..6840]);
    let db = mix.normalization(span.clone(), |_, _| Ok(())).unwrap();
    assert!(d.effect("Normalize", Some(Effect::Gain(db))));
    let peak = mixdown(&d)[100][0];
    assert!((peak - 10f32.powf(-1. / 20.)).abs() < 0.00001);
    let mix = Mix::isolated(&d);
    assert!(mix.join(span.clone(), |_, _| Err("Cancel".into())).is_err());
    let clip = mix.join(span, |_, _| Ok(())).unwrap();
    d.add(clip, String::new(), Placement::Join).unwrap();
    let frames = mixdown(&d);
    assert_eq!(frames.len(), 9000);
    assert_eq!(frames[8080], [peak; 2]);
    assert_eq!(frames[6280], [0.; 2]);
}

#[test]
fn document_commands_preserve_selection_on_rejection_and_never_expose_transport() {
    use serde_json::json;
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join("raw.wav");
    stereo(&path);
    let mut d = doc(&path);
    let original = mixdown(&d);
    for op in ["record", "open", "save", "export", "transcribe", "devices", "paste", "play"] {
        assert!(document_api::apply(&mut d, &json!({"op":op})).is_err());
    }
    assert!(document_api::apply(&mut d, &json!({"op":"gain","start":80,"end":180,"db":500})).is_err());
    assert_eq!(d.edit.cursor, 0);
    document_api::apply(&mut d, &json!({"op":"gain","start":80,"end":180,"db":-6})).unwrap();
    let result = mixdown(&d);
    assert_eq!(result[79], original[79]);
    assert!(result[80][0] < original[80][0]);
    assert_eq!(result[180], original[180]);
    document_api::apply(&mut d, &json!({"op":"undo"})).unwrap();
    assert_eq!(d.edit.cursor, 0);
    assert_eq!(mixdown(&d), original);
}

#[test]
fn multitrack_controls_fit_wide_and_tiled_editor_panels() {
    use olo_kit::{Child, Cx, Element, ParentElement as _, Styled as _, div, metrics as m};

    struct Host(Child<Workspace>);
    impl View for Host {
        type Message = ();
        fn body(&mut self, _: &mut Cx<Self>) -> Element {
            div().size_full().p(px(m::WINDOW_INSET)).child(self.0.element())
        }
    }

    let mut lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("International field recording and the rest of a very long file name.wav");
    stereo(&path);
    let mut d = doc(&path);
    d.add(Clip::open(&path, |_, _| Ok(())).unwrap(), "Line input".into(), Placement::Track).unwrap();
    d.seek(150, false);
    d.edit("marker");
    let mut errors = Vec::new();
    for (mode, width, height) in [
        ("quiet:input", 370., 215.),
        ("auto:mixer", 820., 520.),
        ("linear:effects", 775., 395.),
        ("auto:markers", 635., 310.),
        ("linear:transcript", 386., 269.),
        ("quiet:library", 895., 570.),
        ("linear:history", 935., 400.),
        ("linear", 390., 162.),
    ] {
        let project = d.clone();
        let found = lint.window(&WindowOptions::new("Sound Recorder", width, height), move |cx| {
            Host(cx.new_view(|cx| {
                let mut editor = Workspace::new(cx);
                editor.configure(mode, cx);
                editor.loaded(project.clone(), cx);
                editor
            }))
        });
        errors.extend(found.into_iter().map(|mut finding| {
            finding.text = format!("{mode} {}", finding.text);
            finding
        }));
    }
    lint::assert_clean("Sound Recorder", &errors);
}

#[test]
fn realtime_mix_responds_to_fader_changes_in_an_open_audio_reader() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("channels.wav");
    let mut output = WavWriter::create(&path, WavSpec { channels: 2, sample_rate: 48000, bits_per_sample: 16, sample_format: SampleFormat::Int }).unwrap();
    for _ in 0..16384 {
        output.write_sample(8192i16).unwrap();
        output.write_sample(-16384i16).unwrap();
    }
    output.finalize().unwrap();
    let mut d = doc(&path);
    let [left, right] = d.assets[0].waveform.stereo(500..2000);
    assert_eq!((left.high, left.low, right.high, right.low), (0.25, 0., 0., -0.5));
    let (mix, console) = Mix::live(&d);
    let mut samples = WavReader::new(mix.input(d.edit.frames.clone()).open().unwrap().0).unwrap().into_samples::<f32>();
    assert_eq!(samples.next().unwrap().unwrap(), 0.25);
    assert_eq!(samples.next().unwrap().unwrap(), -0.5);
    d.change("Pan", |scene, i| {
        scene.tracks[i].pan = 100;
        scene.tracks[i].channels = Channels::Swap;
    });
    console.update(&d);
    assert_eq!(samples.nth(8190).unwrap().unwrap(), 0.);
    assert_eq!(samples.next().unwrap().unwrap(), 0.25);
    d.edit("mute");
    console.update(&d);
    assert!(samples.skip(8192).all(|s| s.unwrap() == 0.));
}

#[test]
fn legacy_trim_and_pending_recording_survive_an_upgrade_without_opening_a_device() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join("original.wav");
    stereo(&path);
    let original = doc(&path);
    let old = serde_json::json!({"take":original.assets[0].take.handoff(),"edit":[32,364,131,99],"dirty":true});
    let d = project::restore(&old, |_, _| Ok(())).unwrap();
    assert_eq!(d.edit.selection(), 67..99);
    assert_eq!(mixdown(&d), mixdown(&original)[32..364]);
    let mut current = project::handoff(&d);
    let pending = Clip::open(&path, |_, _| Ok(())).unwrap();
    current["pending"] = pending.take.handoff();
    current["title"] = "Second input".into();
    let mut recovered = project::restore(&current, |_, _| Ok(())).unwrap();
    assert_eq!(recovered.scene.tracks.len(), 2);
    assert_eq!(recovered.scene.end(), 467);
    assert!(recovered.edit("undo"));
    assert_eq!(mixdown(&recovered), mixdown(&d));
}

#[test]
fn recording_recovery_reuses_complete_blocks_and_keeps_its_own_tail() {
    use super::audio::Take;
    use std::os::unix::fs::{MetadataExt, symlink};
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let a = folder.path().join("one");
    let b = folder.path().join("two");
    for dir in [&a, &b] {
        fs::create_dir(dir).unwrap();
        fs::set_permissions(dir, fs::Permissions::from_mode(0o700)).unwrap();
    }
    let take = Take::new(WavSpec { channels: 2, sample_rate: 48000, bits_per_sample: 32, sample_format: SampleFormat::Float }).unwrap();
    let count = 4 * 1024 * 1024 / 8 + 1;
    take.append(&vec![0u8; count * 8]).unwrap();
    let live = |n| Document::new(Clip { waveform: take.waveform(n, |_, _| Ok(())).unwrap(), take: take.clone() }, None);
    assert_eq!(project::backup(&a, None, &live(count))["version"], 2);
    take.append(&[0.25f32.to_le_bytes(), (-0.25f32).to_le_bytes()].concat()).unwrap();
    assert_eq!(project::backup(&b, Some(&a), &live(count + 1))["version"], 2);
    let inode = |p: &Path, name: &str| fs::metadata(p.join(name)).unwrap().ino();
    assert_eq!(inode(&a, "take-0-0.pcm"), inode(&b, "take-0-0.pcm"));
    assert_ne!(inode(&a, "take-0-1.pcm"), inode(&b, "take-0-1.pcm"));
    assert_eq!(project::recover(&a, |_, _| Ok(())).unwrap().scene.end(), count);
    fs::remove_dir_all(a).unwrap();
    let recovered = project::recover(&b, |_, _| Ok(())).unwrap();
    let samples = recovered.assets[0].take.input(count..count + 1).open().unwrap().0;
    assert_eq!(WavReader::new(samples).unwrap().into_samples::<f32>().collect::<hound::Result<Vec<_>>>().unwrap(), [0.25, -0.25]);
    let block = b.join("take-0-1.pcm");
    let outside = folder.path().join("outside");
    fs::rename(&block, &outside).unwrap();
    symlink(&outside, &block).unwrap();
    assert!(project::recover(&b, |_, _| Ok(())).is_err());
}

#[test]
fn saving_an_edit_after_undo_keeps_redo_audio_only_as_long_as_it_can_be_restored() {
    let folder = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = folder.path().join("original.wav");
    stereo(&path);
    let mut d = doc(&path);
    let mut scratch = std::io::Cursor::new(Vec::new());
    let mut burst = WavWriter::new(&mut scratch, WavSpec { channels: 1, sample_rate: 44100, bits_per_sample: 16, sample_format: SampleFormat::Int }).unwrap();
    for _ in 0..512 {
        burst.write_sample(0x3d3di16).unwrap();
    }
    burst.finalize().unwrap();
    let pasted = Clip::read(scratch.into_inner().as_slice(), |_, _| Ok(())).unwrap();
    d.seek(100, false);
    d.add(pasted, String::new(), Placement::Paste).unwrap();
    let original = mixdown(&d);
    d.edit("undo");
    let mut saved = vec![];
    project::write(&d, &mut saved, |_, _| Ok(())).unwrap();
    let mut reloaded = project::read(saved.as_slice(), |_, _| Ok(())).unwrap();
    assert!(reloaded.edit("redo"));
    assert_eq!(mixdown(&reloaded), original);
    reloaded.edit("undo");
    reloaded.add(Clip::open(&path, |_, _| Ok(())).unwrap(), "New branch".into(), Placement::Track).unwrap();
    let mixed = mixdown(&reloaded);
    saved.clear();
    project::write(&reloaded, &mut saved, |_, _| Ok(())).unwrap();
    assert!(!saved.windows(256).any(|w| w == [0x3d; 256]));
    let mut result = project::read(saved.as_slice(), |_, _| Ok(())).unwrap();
    assert_eq!(mixdown(&result), mixed);
    assert!(result.edit("undo") && !result.edit("undo"));
    assert_eq!(mixdown(&result), mixdown(&d));
}

#[test]
fn only_private_reload_keeps_the_original_destination_and_rejects_a_later_replacement() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).unwrap();
    let source = dir.path().join("test.wav");
    let path = dir.path().join("interview.olorec");
    stereo(&source);
    project::write(&doc(&source), &mut fs::File::create(&path).unwrap(), |_, _| Ok(())).unwrap();
    let mut original = project::open(&path, |_, _| Ok(())).unwrap();
    original.edit("mute");
    let mut restored = project::restore(&project::handoff(&original), |_, _| Ok(())).unwrap();
    assert_eq!(restored.path.as_deref(), Some(path.as_path()));
    assert!(restored.dirty() && restored.edit("undo") && !restored.dirty());
    assert!(restored.edit("redo") && restored.dirty());
    assert!(project::backup(dir.path(), None, &restored).is_object());
    let recovered = project::recover(dir.path(), |_, _| Ok(())).unwrap();
    assert!(recovered.path.is_none() && recovered.opened.is_none() && recovered.dirty());
    fs::write(&path, b"someone else's file").unwrap();
    assert!(super::audio::publish(&path, restored.opened, &std::sync::atomic::AtomicBool::new(false), |out| project::write(&restored, out, |_, _| Ok(()))).is_err());
    assert_eq!(fs::read(&path).unwrap(), b"someone else's file");
}

// Flite generates a new utterance in memory. This test never opens a
// microphone, playback stream, recording or network connection.
#[test]
#[ignore = "Set OLO_RECORDER_GGML to a local Whisper model. Requires the Flite SLT voice."]
fn local_cpu_transcription_seeks_to_the_selected_phrase_and_honors_cancellation() {
    use super::{speech, timeline::Cue};
    use libloading::Library;
    use std::{
        ffi::{c_char, c_int, c_short, c_void},
        path::PathBuf,
        sync::{
            Arc,
            atomic::{AtomicBool, Ordering},
        },
    };

    #[repr(C)]
    struct Wave {
        kind: *const c_char,
        rate: c_int,
        frames: c_int,
        channels: c_int,
        samples: *const c_short,
    }
    let path = PathBuf::from(std::env::var_os("OLO_RECORDER_GGML").expect("choose a local GGML recognition model"));
    // SAFETY: These are the C ABI and cst_wave layout in Flite 2.
    // Keep the libraries and utterance live until the samples are copied.
    let voice = unsafe {
        let lib = Library::new("libflite.so.1").unwrap();
        let slt = Library::new("libflite_cmu_us_slt.so.1").unwrap();
        let init = lib.get::<unsafe extern "C" fn() -> c_int>(b"flite_init").unwrap();
        let register = slt.get::<unsafe extern "C" fn(*const c_char) -> *mut c_void>(b"register_cmu_us_slt").unwrap();
        let unregister = slt.get::<unsafe extern "C" fn(*mut c_void)>(b"unregister_cmu_us_slt").unwrap();
        let say = lib.get::<unsafe extern "C" fn(*const c_char, *mut c_void) -> *mut Wave>(b"flite_text_to_wave").unwrap();
        let release = lib.get::<unsafe extern "C" fn(*mut Wave)>(b"delete_wave").unwrap();
        assert_eq!(init(), 0);
        let v = register(std::ptr::null());
        assert!(!v.is_null());
        let wave = say(c"Please put the red book on the table. The blue book belongs on the shelf.".as_ptr(), v);
        assert!(!wave.is_null());
        let w = &*wave;
        assert_eq!((w.rate, w.channels), (16000, 1));
        assert!((16000..160000).contains(&w.frames) && !w.samples.is_null());
        let samples = std::slice::from_raw_parts(w.samples, w.frames as usize).to_vec();
        release(wave);
        unregister(v);
        samples
    };
    let rate = 48000;
    let mut pcm = std::io::Cursor::new(Vec::new());
    let mut wav = WavWriter::new(&mut pcm, WavSpec { sample_rate: rate, channels: 1, bits_per_sample: 16, sample_format: SampleFormat::Int }).unwrap();
    let padding = rate as usize;
    for _ in 0..padding {
        wav.write_sample(0i16).unwrap()
    }
    for sample in &voice {
        for _ in 0..3 {
            wav.write_sample(*sample).unwrap();
        }
    }
    for _ in 0..padding {
        wav.write_sample(0i16).unwrap()
    }
    wav.finalize().unwrap();
    let mut d = Document::new(Clip::read(pcm.into_inner().as_slice(), |_, _| Ok(())).unwrap(), None);
    let range = padding..padding + voice.len() * 3;
    d.seek(range.start, false);
    d.seek(range.end, true);
    Arc::make_mut(&mut d.scene).words = Arc::new(vec![Cue { at: 0, text: "Before".into() }, Cue { at: range.end, text: "After".into() }]);
    let mix = Mix::of(&d);
    let stop = AtomicBool::new(false);
    let cancelled = speech::transcribe(&mix, range.clone(), &path, &stop, |at, _| {
        if at > 0 {
            stop.store(true, Ordering::Release);
        }
        Ok(())
    });
    assert!(cancelled.is_err() && stop.load(Ordering::Acquire));
    stop.store(false, Ordering::Release);
    let mut progress = 0;
    let words = speech::transcribe(&mix, range.clone(), &path, &stop, |at, total| {
        assert_eq!(total, range.len());
        assert!(at >= progress && at <= total);
        progress = at;
        Ok(())
    })
    .unwrap();
    assert_eq!(progress, range.len());
    assert_eq!(words.first().unwrap().text, "Before");
    assert_eq!(words.last().unwrap().text, "After");
    let recognized = &words[1..words.len() - 1];
    let text = recognized.iter().map(|c| c.text.to_lowercase()).collect::<Vec<_>>().join(" ");
    assert!(text.contains("book") && text.contains("table"), "{text}");
    assert!(recognized.iter().all(|c| range.contains(&c.at)));
    let at = recognized[0].at;
    let prefix = super::controls::clock(at, rate);
    d.change("Transcribe", |s, _| s.words = Arc::new(words));
    let _lint = lint::Lint::new();
    let w = olo_kit::open_window(WindowOptions::new("Sound Recorder", 820., 430.), move |cx| {
        let mut editor = Workspace::new(cx);
        editor.loaded(d, cx);
        editor.configure("linear:transcript", cx);
        editor
    });
    lint::settle(&w);
    let cue = drawn(&w, move |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Row" && n.name.as_ref().is_some_and(|s| s.starts_with(&prefix)))).unwrap();
    let pos = point(px(cue.x + cue.width / 2.), px(cue.y + cue.height / 2.));
    for down in [true, false] {
        drawn(&w, move |cx| cx.headless_button(pos, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    let selection = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, _| v.doc.as_ref().unwrap().edit.selection()).unwrap());
    assert_eq!(selection, at..at);
    w.close();
}

#[test]
fn mixed_rate_clips_keep_their_timing_and_filter_state_across_splits_and_reopening() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("stereo.wav");
    stereo(&path);
    let mut d = doc(&path);
    let mut memory = std::io::Cursor::new(Vec::new());
    let mut input = WavWriter::new(&mut memory, WavSpec { channels: 1, sample_rate: 48000, bits_per_sample: 16, sample_format: SampleFormat::Int }).unwrap();
    for i in 0..4801 {
        input.write_sample(if i < 4000 { 10000i16 } else { 50 }).unwrap();
    }
    input.finalize().unwrap();
    let clip = Clip::read(memory.into_inner().as_slice(), |_, _| Ok(())).unwrap();
    d.seek(200, false);
    d.add(clip, "Imported".into(), Placement::Track).unwrap();
    assert_eq!(d.edit.selection(), 200..4611);
    assert!(d.edit("solo"));
    assert!(d.effect("Tone", Some(Effect::Tone { low: 5, middle: 0, high: -3 })));
    assert!(d.effect("Compressor", Some(Effect::Compressor { threshold: -24, ratio: 4 })));
    let before = mixdown(&d);
    assert!(before[..200].iter().all(|f| *f == [0., 0.]));
    assert!(before[2300][0] > 0. && before[2300][0] < 0.25);
    d.seek(1573, false);
    assert!(d.edit("split"));
    let mut bytes = Vec::new();
    project::write(&d, &mut bytes, |_, _| Ok(())).unwrap();
    let after = project::read(bytes.as_slice(), |_, _| Ok(())).unwrap();
    assert!(mixdown(&after) == before, "a split changed the filtered samples");
    let (playback, _) = Mix::live(&after);
    let duration = olo_preview::audio::probe(&playback.input(200..4611)).unwrap();
    assert!((duration - 4411. / 44100.).abs() < 0.000001);
}

#[test]
fn seeking_by_a_marker_keeps_the_selected_track_for_the_next_edit() {
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("cue.wav");
    stereo(&path);
    let mut d = doc(&path);
    d.add(Clip::open(&path, |_, _| Ok(())).unwrap(), "Second".into(), Placement::Track).unwrap();
    d.seek(200, false);
    assert!(d.edit("marker"));
    d.seek(0, false);
    let w = olo_kit::open_window(WindowOptions::new("Sound Recorder", 820., 480.), move |cx| {
        let mut editor = Workspace::new(cx);
        editor.loaded(d, cx);
        editor
    });
    lint::settle(&w);
    let plot = drawn(&w, |cx| agent::tree(cx).nodes.into_iter().find(|n| n.role == "Image")).unwrap();
    let before = drawn(&w, |cx| cx.update_main_view(|v: &mut Workspace, cx| v.agent_document(&serde_json::json!({"action":"inspect"}), cx).unwrap()["revision"].as_u64().unwrap()).unwrap());
    assert!(before < 1u64 << 53);
    let cue = point(px(plot.x + plot.width / 2. + 12.), px(plot.y - olo_kit::metrics::CONTROL_HEIGHT / 2.));
    for down in [true, false] {
        drawn(&w, move |cx| cx.headless_button(cue, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    let position = drawn(&w, |cx| {
        cx.update_main_view(|v: &mut Workspace, _| {
            let d = v.doc.as_ref().unwrap();
            (d.track, d.edit.selection())
        })
        .unwrap()
    });
    assert_eq!(position, (1, 200..200));
    // Repeating Add Marker at that cursor must not stack a second,
    // unreachable label behind the first. A rename is one undo step.
    drawn(&w, move |cx| {
        cx.update_main_view(|v: &mut Workspace, cx| {
            let stale = serde_json::json!({"action":"edit","op":"remove-marker","revision":before});
            assert!(v.agent_document(&stale, cx).is_err());
            let fresh = v.agent_revision(cx);
            assert_ne!(before, fresh);
            assert!(!v.command("marker", cx));
            let d = v.doc.as_mut().unwrap();
            assert_eq!(d.scene.markers.len(), 1);
            let original = d.scene.markers[0].text.clone();
            let change = serde_json::json!({"action":"edit","op":"marker","text":"Ending","revision":fresh});
            let reply = v.agent_document(&change, cx).unwrap();
            assert_eq!(reply["revision"].as_u64().unwrap(), v.agent_revision(cx));
            assert_ne!(v.agent_revision(cx), fresh);
            let d = v.doc.as_mut().unwrap();
            assert_eq!(d.scene.markers.len(), 1);
            assert_eq!(d.scene.markers[0].text, "Ending");
            assert!(d.edit("undo"));
            assert_eq!(d.scene.markers[0].text, original);
        })
        .unwrap();
    });
    w.close();
}

#[test]
fn a_personal_layout_can_move_transport_and_supply_gain_without_modifying_the_take() {
    use olo_kit::parts::Part;
    use std::sync::Arc;
    fn control(kind: &str, children: Vec<Part>) -> Part {
        Part { kind: kind.to_owned(), children, ..Default::default() }
    }
    let _lint = lint::Lint::new();
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("input.wav");
    stereo(&path);
    let d = doc(&path);
    let input = mixdown(&d);
    let window = olo_kit::open_window(WindowOptions::new("Sound Recorder", 780., 390.), move |cx| {
        let mut editor = Workspace::new(cx);
        editor.loaded(d, cx);
        let mut gain = control("SelectionGain", vec![]);
        gain.props.insert("db".into(), (-6).into());
        let mut apply = control("AudioButton", vec![]);
        apply.props.insert("command".into(), "gain".into());
        let tools = control("AudioInspector", vec![gain, apply]);
        let top = control("AudioTransport", vec![control("PlaybackButton", vec![]), control("StopButton", vec![])]);
        let layout = control("DocumentModel", vec![top, control("AudioWorkspace", vec![tools, control("TrackTimeline", vec![])])]);
        editor.set_composition(Some(Arc::new(layout)), cx);
        editor
    });
    lint::until_drawn(&window, "the gain controls", |w, _| w.idle());
    let nodes = drawn(&window, |cx| agent::tree(cx).nodes);
    let by_name = |name: &str| nodes.iter().find(|n| n.name.as_deref() == Some(name));
    assert!(by_name("Play").unwrap().y < by_name("Waveform").unwrap().y);
    assert!(by_name("Record").is_none());
    assert!(by_name("Save").is_none());
    assert!(drawn(&window, |cx| cx.update_main_view(|w: &mut Workspace, cx| !w.session_blocked(cx))).unwrap());
    let apply = by_name("Apply Gain").unwrap();
    let at = point(px(apply.x + apply.width / 2.), px(apply.y + apply.height / 2.));
    for down in [true, false] {
        drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
    }
    let edited = drawn(&window, |cx| {
        cx.update_main_view(|w: &mut Workspace, cx| {
            w.set_composition(None, cx);
            w.doc.clone()
        })
    })
    .unwrap()
    .unwrap();
    let rendered = mixdown(&edited);
    assert!((rendered[210][0] - input[210][0] * 10f32.powf(-6. / 20.)).abs() < 0.0001);
    assert!(drawn(&window, |cx| cx.update_main_view(|w: &mut Workspace, cx| w.command("undo", cx) && !w.session_blocked(cx))).unwrap());
    window.close();
}

#[test]
fn a_scale_only_waveform_offers_no_inspector_commands_but_tracks_can_hide_a_real_inspector() {
    use olo_kit::MenuItem;
    let _lint = lint::Lint::new();
    let window = olo_kit::open_window(WindowOptions::new("Sound Recorder", 780., 390.), Workspace::new);
    for support in [Some(false), Some(true), None] {
        let (offered, accepted) = drawn(&window, move |cx| {
            cx.update_main_view(|w: &mut Workspace, cx| {
                w.configure("linear", cx);
                let model = support.map(|enabled| {
                    let mut parts = super::composition::legacy("tracks");
                    std::sync::Arc::make_mut(&mut parts).props.insert("hasInspector".into(), enabled.into());
                    parts
                });
                w.set_composition(model, cx);
                let offered = w.menus(cx).into_iter().flat_map(|menu| menu.items).any(|item| matches!(item, MenuItem::Action(a) if a.command.as_str() == "show-mixer"));
                (offered, w.command("show-mixer", cx))
            })
        })
        .unwrap();
        let available = support.unwrap_or(true);
        assert_eq!((offered, accepted), (available, available));
        let input = drawn(&window, |cx| agent::tree(cx).nodes.iter().any(|n| n.role == "Button" && n.name.as_deref() == Some("Input")));
        assert_eq!(input, available);
    }
    window.close();
}

#[test]
fn replacing_the_transport_during_capture_stops_and_keeps_the_audio() {
    use olo_kit::parts::Part;
    let _lint = lint::Lint::new();
    let timeout = Duration::from_secs(5);
    let (opened, source) = mpsc::channel();
    let (notice, wave) = mpsc::channel();
    let (finished, result) = mpsc::channel();
    let stop = capture::start_with(
        capture::Setup::default(),
        move |_, input| {
            opened.send(input).unwrap();
            Ok((|_| Ok(()), None))
        },
        move || notice.send(()).unwrap(),
        move |done| finished.send(done).unwrap(),
    )
    .unwrap();
    let source = source.recv_timeout(timeout).unwrap();
    source.samples(&[0., 0.25, -0.75, 0.]);
    wave.recv_timeout(timeout).unwrap();
    let window = olo_kit::open_window(WindowOptions::new("Sound Recorder", 840., 430.), move |cx| {
        let mut editor = Workspace::new(cx);
        editor.configure("linear:input", cx);
        editor.activity = super::Activity::Recording { live: stop.preview(), stop };
        editor
    });
    lint::until_drawn(&window, "the recording controls", |_, _| true);
    let control = |name: &'static str| drawn(&window, move |cx| agent::tree(cx).nodes.into_iter().find(|n| n.name.as_deref() == Some(name)));
    let click = |name: &'static str| {
        let n = control(name).unwrap_or_else(|| panic!("missing {name}"));
        assert!(n.enabled, "{name}");
        let at = point(px(n.x + n.width / 2.), px(n.y + n.height / 2.));
        for down in [true, false] {
            drawn(&window, move |cx| cx.headless_button(at, MouseButton::Left, down)).recv_timeout(DRAWN_GUARD).unwrap();
        }
    };
    let next_preview = || {
        wave.recv_timeout(timeout).expect("a recording update");
        drawn(&window, |cx| {
            cx.update_main_view(|w: &mut Workspace, cx| {
                let super::Activity::Recording { stop, live } = &mut w.activity else { panic!("capture ended") };
                *live = stop.preview();
                cx.invalidate();
            })
        })
        .unwrap();
    };
    assert!(control("Stop").unwrap().enabled);
    assert!(!control("Clear Clipping").unwrap().enabled);
    source.samples(&[1.25]);
    click("Pause");
    next_preview();
    assert!(control("Clip").is_some());
    source.samples(&[0.75, -0.75]);
    click("Clear Clipping");
    assert!(control("Clip").is_none());
    click("Resume");
    next_preview();
    assert!(control("Pause").unwrap().enabled);
    source.samples(&[0.125]);
    drawn(&window, |cx| {
        cx.update_main_view(|w: &mut Workspace, cx| {
            let surface = Part { kind: "TrackTimeline".to_owned(), ..Default::default() };
            let area = Part { kind: "AudioWorkspace".to_owned(), children: vec![surface], ..Default::default() };
            let model = Part { kind: "DocumentModel".to_owned(), children: vec![area], ..Default::default() };
            w.set_composition(Some(std::sync::Arc::new(model)), cx);
        });
    });
    let clip = result.recv_timeout(timeout).unwrap().clip.unwrap();
    assert_eq!(clip.waveform.frames, 6);
    let reader = WavReader::new(clip.take.input(0..6).open().unwrap().0).unwrap();
    assert_eq!(reader.into_samples::<i16>().collect::<hound::Result<Vec<_>>>().unwrap(), [0, 8192, -24576, 0, i16::MAX, 4096]);
    window.close();
}

#[test]
fn a_selected_stream_never_falls_back_to_desktop_and_stop_keeps_queued_frames() {
    use capture::{Devices, Port, Setup, Source};
    use olo_system::audio::Stream;
    let guard = Duration::from_secs(5);
    let stream = Stream { index: 12, output: 4, pid: Some(40), app: "Field notes".into(), playing: true };
    let selected = Source::Application("desk.monitor".into(), stream.clone());
    let paused = Source::Application("desk.monitor".into(), Stream { playing: false, ..stream.clone() });
    let replacement = Source::Application("desk.monitor".into(), Stream { pid: Some(41), ..stream });
    for (source, available, expected) in [
        (Source::Microphone("line-in".into()), selected.clone(), Some(0.25)),
        (Source::Desktop("desk.monitor".into()), selected.clone(), Some(0.5)),
        (selected.clone(), paused, Some(0.75)),
        (selected.clone(), replacement, None),
    ] {
        let mic = source.mic();
        let setup = Setup { source, stereo: true, headphones: Some("headset".into()), gain: 0 };
        let (opened, input) = mpsc::channel();
        let (heard, monitor) = mpsc::channel();
        let (notice, wave) = mpsc::channel();
        let (resume, go) = mpsc::channel();
        let (finished, result) = mpsc::channel();
        let stop = capture::start_with(
            setup.clone(),
            move |start, input| {
                capture::connect(
                    setup,
                    start,
                    input,
                    || Ok(Devices { inputs: vec![("Field notes".into(), available.clone())], outputs: vec![("Headset".into(), "headset".into())] }),
                    move |_, input, port, channels| {
                        assert_eq!(channels, 2);
                        let sample = match port {
                            Port::Fixed(name) if name == "line-in" => 0.25,
                            Port::Fixed(name) if name == "desk.monitor" => 0.5,
                            Port::Stream(name, 12) if name == "desk.monitor" => 0.75,
                            _ => panic!("unexpected recording source"),
                        };
                        input.samples(&[sample, -sample]);
                        opened.send(input).unwrap();
                        Ok(|_| Ok(()))
                    },
                    move |_, sink, channels| {
                        assert_eq!((sink, channels), ("headset", 2));
                        Ok(Box::new(move |samples| heard.send(samples.to_vec()).unwrap()))
                    },
                )
            },
            move || {
                notice.send(()).unwrap();
                go.recv_timeout(guard).unwrap();
            },
            move |r| finished.send(r).unwrap(),
        )
        .unwrap();
        let Some(first) = expected else {
            let denied = result.recv_timeout(guard).unwrap();
            assert!(denied.clip.is_none() && denied.error.is_some());
            assert!(input.try_recv().is_err());
            continue;
        };
        let input = input.recv_timeout(guard).unwrap();
        wave.recv_timeout(guard).unwrap();
        assert_eq!(stop.levels().peak, [first, first]);
        // Hold the worker just after its first preview. These samples
        // reached the audio callback before Stop and belong in the WAV.
        input.samples(&[0.125, -0.125, 0., 0.]);
        stop.request();
        input.samples(&[1., -1.]);
        resume.send(()).unwrap();
        let finished = result.recv_timeout(guard).unwrap();
        assert!(finished.error.is_none());
        let take = finished.clip.unwrap();
        assert_eq!(take.waveform.frames, 3);
        let audio = WavReader::new(take.take.input(0..3).open().unwrap().0).unwrap().into_samples::<i16>().collect::<hound::Result<Vec<_>>>().unwrap();
        let pcm = (first * 32768.) as i16;
        assert_eq!(audio, [pcm, -pcm, 4096, -4096, 0, 0]);
        if mic {
            assert_eq!(monitor.try_recv().unwrap(), [pcm, -pcm]);
        }
        assert!(monitor.try_recv().is_err());
    }
}

#[test]
fn noise_floor_eq_and_compression_change_the_rendered_level_without_shifting_stereo() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("dynamics.wav");
    let spec = WavSpec { channels: 2, sample_rate: 48000, bits_per_sample: 16, sample_format: SampleFormat::Int };
    let mut data = WavWriter::create(&path, spec).unwrap();
    for index in 0..24000 {
        let level = if index < 12000 { 32i16 } else { 16384 };
        data.write_sample(level).unwrap();
        data.write_sample(-level / 2).unwrap();
    }
    data.finalize().unwrap();
    let mut d = doc(&path);
    let original = mixdown(&d);
    assert!(d.effect("Noise", Some(Effect::ReduceNoise { floor: -40 })));
    let quiet = mixdown(&d);
    assert!(quiet[11000][0].abs() < original[11000][0] * 0.15);
    assert_eq!(quiet[22000], original[22000]);
    assert!(d.edit("undo"));
    assert!(d.effect("EQ", Some(Effect::Tone { low: -6, middle: 0, high: 0 })));
    let bass = mixdown(&d)[23000];
    assert!((bass[0] - 0.5 * 10f32.powf(-6. / 20.)).abs() < 0.0001);
    assert!((bass[0] + 2. * bass[1]).abs() < 0.0001);
    assert!(d.edit("undo"));
    assert!(d.effect("Compress", Some(Effect::Compressor { threshold: -18, ratio: 3 })));
    let compressed = mixdown(&d);
    let steady = compressed[23000];
    let expected_db = -18. + (18. + 20. * 0.5f32.log10()) / 3.;
    assert!((20. * steady[0].log10() - expected_db).abs() < 0.02);
    assert!((steady[0] + 2. * steady[1]).abs() < 0.0001);
    assert_eq!(compressed[11000], original[11000]);
    assert!(d.edit("undo"));
    assert_eq!(mixdown(&d), original);
}

#[test]
fn looping_joins_exact_selection_frames_and_releasing_loop_finishes_this_turn() {
    let dir = tempfile::tempdir_in("/var/tmp").unwrap();
    let path = dir.path().join("loop.wav");
    stereo(&path);
    let d = doc(&path);
    let original = mixdown(&d);
    let (mix, console) = Mix::live(&d);
    for span in [19..20, 31..168, 75..394] {
        let cycle = &original[span.clone()];
        console.repeat(true);
        let stream = mix.playback(span.clone()).open().unwrap().0;
        let mut reader = WavReader::new(stream).unwrap();
        let frames = 4096 + span.len() / 2;
        let mut samples = reader.samples::<f32>();
        for i in 0..frames * 2 {
            assert_eq!(samples.next().unwrap().unwrap(), cycle[(i / 2) % cycle.len()][i % 2]);
        }
        console.repeat(false);
        let mut tail = Vec::new();
        reader.into_inner().take(8 * cycle.len() as u64 + 1).read_to_end(&mut tail).unwrap();
        let left = (cycle.len() - frames % cycle.len()) % cycle.len();
        assert_eq!(tail.len(), left * 8);
        for (i, bytes) in tail.as_chunks::<4>().0.iter().enumerate() {
            assert_eq!(f32::from_le_bytes(*bytes), cycle[cycle.len() - left + i / 2][i % 2]);
        }
        console.repeat(true);
        let export = WavReader::new(mix.input(span.clone()).open().unwrap().0).unwrap();
        assert_eq!(export.duration() as usize, cycle.len());
        console.repeat(false);
        let once = WavReader::new(mix.playback(span).open().unwrap().0).unwrap().into_inner();
        let mut bytes = Vec::new();
        once.take(8 * cycle.len() as u64 + 1).read_to_end(&mut bytes).unwrap();
        assert_eq!(bytes.len(), cycle.len() * 8);
    }
}
