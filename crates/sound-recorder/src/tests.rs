use std::{fs, io::Read, os::unix::fs::PermissionsExt, path::Path, sync::mpsc, time::Duration};

use hound::{SampleFormat, WavReader, WavSpec, WavWriter};
use olo_kit::{
    MouseButton, View, WindowOptions, agent,
    files::Identity,
    lint::{self, DRAWN_GUARD, drawn},
    point, px,
};

use super::{Clip, Workspace, capture};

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
    let (preview, take, frames) = drawn(&window, |cx| {
        cx.update_main_view(|w: &mut Workspace, cx| {
            let doc = w.doc.as_ref()?;
            let preview = doc.clip.take.input(doc.edit.playback());
            w.command("trim", cx);
            let doc = w.doc.as_ref()?;
            Some((preview, doc.clip.take.clone(), doc.edit.frames.clone()))
        })
        .flatten()
    })
    .unwrap();
    take.save(frames, &saved, None, |_, _| Ok(())).unwrap();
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
    assert!(take.save(0..100, &dest, asked, |done, _| if done > 0 { Err("cancel".into()) } else { Ok(()) }).is_err());
    assert_eq!(fs::read(&dest).unwrap(), b"old take");
    fs::write(&dest, b"another take").unwrap();
    assert!(take.save(0..100, &dest, asked, |_, _| Ok(())).is_err());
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
    let protect = || fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
    assert!(
        clip.take
            .save(0..100, &path, asked, |done, total| {
                if done == total {
                    protect();
                }
                Ok(())
            })
            .is_err()
    );
    assert!(clip.take.save(0..100, &path, asked, |_, _| Ok(())).is_err());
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
            move |_, input| {
                opened.send(input).unwrap();
                Ok(stream)
            },
            move || shown.send(()).unwrap(),
            move |result| done.send(result).unwrap(),
        )
        .unwrap();
        let input = input.recv_timeout(guard).expect("opening the sample source");
        input.samples(&[0., -1.25, 0.5, 1.25, -0.25, 0.]);
        shown_rx.recv_timeout(guard).expect("the first live waveform");
        let live = capture.preview().unwrap();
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
