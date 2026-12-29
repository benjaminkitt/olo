//! Remote Desktop's display on the person's own desktop (`REMOTE-1`,
//! `remote_desktop`): drawn on the primary GPU into a texture of its own,
//! as a headless screen is, on a timer of its own, whether the computer's
//! own displays are on or not (`UdevData::displays_off` stops their
//! frames, never this one's). What it shows reaches the service through
//! screen capture, as any display's does. It rests as a display does:
//! after `render::IDLE_FRAMES` frames with nothing new it looks again
//! only when woken (`Backend::wake`), or after `render::rest_for`.

use std::time::{Duration, Instant};

use smithay::{
    backend::{
        allocator::Fourcc,
        renderer::{Bind, Offscreen, damage::OutputDamageTracker, gles::GlesTexture, sync::SyncPoint},
    },
    output::Output,
    reexports::{
        calloop::{
            RegistrationToken,
            timer::{TimeoutAction, Timer},
        },
        wayland_protocols::wp::presentation_time::server::wp_presentation_feedback,
    },
    utils::{Buffer, Size},
    wayland::presentation::Refresh,
};
use tracing::{info, warn};

use crate::{
    render::CustomRenderElements,
    state::{AnvilState, take_presentation_feedback, update_primary_scanout_output},
    udev::UdevData,
};

/// Its frames, sixty a second at the most.
const FRAME: Duration = Duration::from_nanos(16_666_667);

pub(crate) struct RemoteScreen {
    output: Output,
    /// What it is drawn into, at its mode's size.
    target: GlesTexture,
    damage_tracker: OutputDamageTracker,
    /// When the GPU has finished its last frame.
    drawn: Option<SyncPoint>,
    idle_frames: u32,
    asleep: bool,
    looked: Option<Instant>,
    timer: Option<(RegistrationToken, Instant)>,
}

impl RemoteScreen {
    pub(crate) fn new(output: &Output, target: GlesTexture) -> RemoteScreen {
        RemoteScreen { output: output.clone(), target, damage_tracker: OutputDamageTracker::from_output(output), drawn: None, idle_frames: 0, asleep: true, looked: None, timer: None }
    }

    pub(crate) fn output(&self) -> &Output {
        &self.output
    }

    /// A new mode, and `target` (`texture`) at its size.
    pub(crate) fn resized(&mut self, target: GlesTexture) {
        self.target = target;
        self.damage_tracker = OutputDamageTracker::from_output(&self.output);
    }
}

/// A texture of `size` pixels on the primary GPU for REMOTE-1 to be drawn
/// into. Made before REMOTE-1 takes that size: where the graphics memory
/// has no room for it, the device is refused or REMOTE-1 keeps its size.
/// (It was made at the first frame, the old one already gone: a failure
/// there left REMOTE-1 undrawn for good.)
pub(crate) fn texture(state: &mut UdevData, size: (i32, i32)) -> Result<GlesTexture, String> {
    let primary = state.primary_gpu;
    let mut renderer = state.gpus.single_renderer(&primary).map_err(|e| format!("no renderer for REMOTE-1: {e:?}"))?;
    let size: Size<i32, Buffer> = size.into();
    let texture = Offscreen::<GlesTexture>::create_buffer(&mut renderer, Fourcc::Abgr8888, size).map_err(|e| format!("no texture for REMOTE-1 at {} × {}: {e:?}", size.w, size.h))?;
    info!(width = size.w, height = size.h, "remote desktop: its display's texture");
    Ok(texture)
}

/// Wake REMOTE-1 if it rests and `outputs` (all, for None) name it: it
/// looks now, a frame after its last look at the soonest.
pub(crate) fn wake(state: &mut UdevData, outputs: Option<&[Output]>) {
    let Some(remote) = state.remote.as_mut() else { return };
    if !remote.asleep || outputs.is_some_and(|o| !o.contains(&remote.output)) {
        return;
    }
    remote.asleep = false;
    let now = Instant::now();
    let at = remote.looked.map_or(now, |l| (l + FRAME).max(now));
    schedule(state, at);
}

/// Its next look at `at` (sooner than one set, never later).
pub(crate) fn schedule(state: &mut UdevData, at: Instant) {
    let handle = state.loop_handle.clone();
    let Some(remote) = state.remote.as_mut() else { return };
    if remote.timer.as_ref().is_some_and(|(_, when)| *when <= at) {
        return;
    }
    if let Some((token, _)) = remote.timer.take() {
        handle.remove(token);
    }
    let token = handle.insert_source(Timer::from_deadline(at), |_, _, state| {
        if let Some(remote) = state.backend_data.remote.as_mut() {
            remote.timer = None;
        }
        look(state);
        TimeoutAction::Drop
    });
    remote.timer = token.ok().map(|t| (t, at));
}

/// Stop its timer (it's gone).
pub(crate) fn stop(state: &mut UdevData) {
    if let Some((token, _)) = state.remote.take().and_then(|mut r| r.timer.take()) {
        state.loop_handle.remove(token);
    }
}

/// Draw a frame of REMOTE-1 and set its next look.
fn look(state: &mut AnvilState<UdevData>) {
    let now = Instant::now();
    let Some(remote) = state.backend_data.remote.as_mut() else { return };
    // The GPU still on the last: the next frame's time.
    if remote.drawn.as_ref().is_some_and(|s| !s.is_reached()) {
        schedule(&mut state.backend_data, now + FRAME);
        return;
    }
    let was_asleep = std::mem::replace(&mut remote.asleep, false);
    remote.looked = Some(now);
    let output = remote.output.clone();
    let awake = state.keeps_awake();
    let t = Instant::now();
    let new = draw(state, &output);
    state.timings.phase("look (whole)", t);
    for (name, took) in crate::render::take_parts() {
        state.timings.add(name, took);
    }
    let Some(remote) = state.backend_data.remote.as_mut() else { return };
    let new = new && !(was_asleep && crate::render::warm_changed(&output)) || awake;
    remote.idle_frames = if new { 0 } else { remote.idle_frames.saturating_add(1) };
    if remote.idle_frames >= crate::render::IDLE_FRAMES && crate::render::rests(true) {
        remote.asleep = true;
        schedule(&mut state.backend_data, now + crate::render::rest_for());
    } else {
        schedule(&mut state.backend_data, now + FRAME);
    }
}

/// Compose REMOTE-1 into its texture, and take what is asked of it
/// (shots, screen capture); whether anything on it was new.
fn draw(state: &mut AnvilState<UdevData>, output: &Output) -> bool {
    let Some(area) = state.space.output_geometry(output) else { return false };
    let start = Instant::now();
    let frame_target = state.clock.now() + FRAME;
    let t = Instant::now();
    state.pre_repaint(output, frame_target);
    state.timings.phase("pre_repaint", t);
    let desktop_color = state.desktop_color(output);
    let twitcher = state.twitcher_entries();
    let locked = state.lock.locked();
    let here = if state.captures.pending() { state.capture_windows_on(output, locked) } else { Vec::new() };
    let desk = if state.captures.workspace_pending() { state.capture_desk(output) } else { Default::default() };
    let sight = state.sight_drawn(output);
    let primary = state.backend_data.primary_gpu;
    let Ok(mut renderer) = state.backend_data.gpus.single_renderer(&primary) else {
        warn!("remote desktop: no renderer for its display");
        return false;
    };
    let mut pending = Vec::new();
    for shot in state.ipc.shots_for(output) {
        let overlays = if locked { crate::lock::elements(&state.lock, &mut renderer, output) } else { Vec::new() };
        pending.push(crate::screenshot::start::<_, GlesTexture>(
            shot,
            &mut renderer,
            output,
            &state.space,
            overlays,
            state.overview.as_ref(),
            desktop_color,
            locked,
            (state.pointer.current_location(), crate::cursor::pictured(&crate::saver::shown_cursor(&state.saver, &state.cursor_status))),
        ));
    }
    super::submit_shots(&state.handle, &mut state.backend_data.readbacks, &mut state.ipc, primary, &mut renderer, pending);
    crate::render::let_go_of_kept_target();
    // What the service captures (and any other program's share).
    state.captures.finish();
    let on_output = |id| here.contains(&id);
    if state.captures.pending() && state.captures.wanted(output, on_output) {
        let pointer = (state.pointer.current_location(), crate::saver::shown_cursor(&state.saver, &state.cursor_status));
        let now = state.clock.now().into();
        let (space, overview, lock) = (&state.space, state.overview.as_ref(), &state.lock);
        let parked = state.parked.0.borrow();
        state.captures.take(&mut renderer, output, now, on_output, |renderer, what, cursor| {
            let overlays = if locked && !matches!(what, crate::capture::Target::Window(_)) { crate::lock::elements(lock, renderer, output) } else { Vec::new() };
            crate::capture::picture(renderer, output, space, &parked, &desk, what, locked, || (overlays, overview, desktop_color, cursor.then_some((pointer.0, &pointer.1))))
        });
    }
    // The pointer, apart, for the service to send as the device's own.
    if state.captures.has_cursors() {
        let status = crate::saver::shown_cursor(&state.saver, &state.cursor_status);
        let now = state.clock.now().into();
        state.captures.cursors(&mut renderer, output, area.to_f64(), now, state.pointer.current_location(), &status);
    }
    let overlays: Vec<CustomRenderElements<_>> = if locked {
        crate::lock::elements(&state.lock, &mut renderer, output)
    } else {
        let scale = output.current_scale().fractional_scale();
        let mut overlays: Vec<CustomRenderElements<_>> = state.hints.elements(&mut renderer, area, scale).into_iter().map(CustomRenderElements::Overlay).collect();
        overlays.extend(twitcher.into_iter().flat_map(|shown| state.twitcher.elements(&mut renderer, &shown, &output.name(), area.size, scale)).map(CustomRenderElements::Overlay));
        overlays.extend(crate::private::shared_rings(output, &state.space, &state.shared_windows).into_iter().map(CustomRenderElements::Warm));
        overlays
    };
    let Some(remote) = state.backend_data.remote.as_mut() else { return false };
    let result = match Bind::bind(&mut renderer, &mut remote.target) {
        Ok(mut fb) => crate::render::render_output(output, &state.space, overlays, &mut renderer, &mut fb, &mut remote.damage_tracker, 1, state.overview.as_ref(), desktop_color, locked, None)
            .map(|r| (r.damage.is_some(), r.sync, r.states))
            .map_err(|e| format!("{e:?}")),
        Err(e) => Err(format!("{e:?}")),
    };
    drop(renderer);
    let new = match result {
        Ok((damaged, sync, states)) => {
            remote.drawn = Some(sync);
            update_primary_scanout_output(&state.space, output, &state.dnd_icon, &state.cursor_status, &states);
            if damaged {
                // (No display to show it: shown as it is drawn.)
                let mut feedback = take_presentation_feedback(output, &state.space, &states);
                feedback.presented(frame_target, Refresh::fixed(FRAME), 0, wp_presentation_feedback::Kind::empty());
                crate::state::felt_framed(&mut state.felt, &state.space, output);
                crate::state::felt_shown(&mut state.felt, output);
                let mut drawn = sight;
                drawn.confirm(&states);
                state.sight_presented(drawn, frame_target.into());
            }
            let t = Instant::now();
            state.post_repaint(output, None, &states);
            state.timings.phase("post_repaint", t);
            damaged
        }
        Err(e) => {
            warn!("remote desktop: its display's frame: {e}");
            false
        }
    };
    state.timings.frame(&output.name(), start.elapsed());
    new
}
