//! A grant covers one local device, one workspace and one control connection.
//! No grant is saved, resumed or accepted from a Rex action.

use std::sync::{
    Arc, OnceLock, Weak,
    atomic::{AtomicBool, Ordering},
};
use std::time::Duration;

use olo_rex_client::{AudioStatus, ControlClient, ControlEvent, DataRejectReason, ListedBlock, RexEndpoint, RexError};
use olo_system::{audio::Device, recording::CaptureStart};
use tokio::sync::watch;

use crate::hub::{HostRuntime, HubState, RexHub};
use crate::ui::WinId;

mod pcm;
#[cfg(test)]
mod tests;

const CREATOR: &str = "com.superlogical.audio";
const BUSY: &str = "Another client is using this audio device.";
const DENIED: &str = "The host denied access to this audio device.";
const UNAVAILABLE: &str = "The host’s audio device is unavailable.";
const CHANGED: &str = "The audio connection changed. Choose the device again.";
const LOST: &str = "This client no longer owns the audio device.";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Direction {
    Microphone,
    Speaker,
}

impl Direction {
    pub const BOTH: [Self; 2] = [Self::Microphone, Self::Speaker];

    fn flavor(self) -> &'static str {
        match self {
            Self::Microphone => "com.superlogical.audio.microphone",
            Self::Speaker => "com.superlogical.audio.speaker",
        }
    }

    fn short(self) -> &'static str {
        match self {
            Self::Microphone => "microphone",
            Self::Speaker => "speaker",
        }
    }
}

#[derive(Clone)]
pub(crate) struct Target {
    pub direction: Direction,
    pub window: WinId,
    pub host: String,
    pub session: String,
    pub destination: String,
    ctrl: ControlClient,
    endpoint: RexEndpoint,
    account: Option<String>,
    protocol: &'static str,
}

fn clean(text: &str) -> String {
    text.chars().filter(|c| !c.is_control() && !matches!(*c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')).take(200).collect()
}

impl Target {
    pub fn selected(host: &HostRuntime, window: WinId, session: &str, direction: Direction) -> Option<Self> {
        let ctrl = host.control.as_ref()?;
        let protocol = ctrl.audio_protocol(direction.flavor())?;
        if ctrl.is_closed() || ctrl.client_id().is_none() || !host.sessions.contains_key(session) {
            return None;
        }
        let endpoint = host.endpoint.as_ref()?;
        let account = ctrl.capabilities().account();
        let account_name = account.as_deref().or(endpoint.account()).unwrap_or("Default account");
        let destination = format!("{} · {} · {}", clean(&endpoint.display()), clean(account_name), clean(session));
        Some(Self { direction, window, host: host.key.clone(), session: session.to_owned(), destination, ctrl: ctrl.clone(), endpoint: host.stream_endpoint()?, account, protocol })
    }

    fn valid(&self, host: &HostRuntime) -> bool {
        host.control
            .as_ref()
            .is_some_and(|c| c.same_connection(&self.ctrl) && !c.is_closed() && c.capabilities().account() == self.account && c.audio_protocol(self.direction.flavor()) == Some(self.protocol))
            && host.sessions.contains_key(&self.session)
    }

    pub fn start(self, hub: &Arc<RexHub>, device: Device) -> Result<(), &'static str> {
        let run = Arc::new(Run::new(self, device));
        let target = &run.target;
        {
            let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            if active(&state, target.direction).is_some() {
                return Err(BUSY);
            }
            let host = state.hosts.get_mut(&target.host).filter(|host| target.valid(host)).ok_or(CHANGED)?;
            host.audio.slots[target.direction as usize] = Some(run.clone());
        }
        hub.audio_notice(None);
        let hub_ref = Arc::downgrade(hub);
        hub.rt_handle().spawn(async move { run.serve(hub_ref).await });
        Ok(())
    }
}

#[derive(Default)]
pub(crate) struct Devices {
    slots: [Option<Arc<Run>>; 2],
}

fn active(state: &HubState, direction: Direction) -> Option<&Arc<Run>> {
    state.hosts.values().find_map(|h| h.audio.slots[direction as usize].as_ref())
}

pub(crate) fn stop(state: &HubState, direction: Direction) {
    if let Some(run) = active(state, direction) {
        run.cancel(String::new());
    }
}

pub(crate) fn window_closed(state: &HubState, window: WinId) {
    for direction in Direction::BOTH {
        if let Some(run) = active(state, direction).filter(|run| run.target.window == window) {
            run.cancel(String::new());
        }
    }
}

pub(crate) fn description(state: &HubState, direction: Direction) -> Option<String> {
    let run = active(state, direction)?;
    let action = if run.stop.borrow().is_some() {
        "Stopping"
    } else if !run.live.load(Ordering::Acquire) {
        "Starting"
    } else if direction == Direction::Microphone {
        "Sharing"
    } else {
        "Receiving"
    };
    Some(format!("{action} {} · {} · {}", direction.short(), clean(&run.device.description), run.target.destination))
}

pub(crate) fn details(state: &HubState, direction: Direction) -> Option<String> {
    let run = active(state, direction)?;
    let status = run.status.borrow();
    let (_, status) = status.as_ref()?;
    let device = status.device.as_deref().filter(|d| !d.is_empty()).unwrap_or(&status.backend);
    let state = if status.listening {
        "Recording"
    } else if status.playing {
        "Playing"
    } else if status.ready {
        "Ready"
    } else {
        "Starting"
    };
    Some(format!("{} · {state}", clean(device)))
}

impl Drop for Devices {
    fn drop(&mut self) {
        for run in self.slots.iter().flatten() {
            run.cancel(CHANGED.into());
        }
    }
}

impl Devices {
    // A session refresh can restore the UI after a gap. It cannot prove
    // uninterrupted ownership of a detached microphone or speaker.
    pub(crate) fn missed(&self, ctrl: &ControlClient, block: Option<&str>) {
        for run in self.slots.iter().flatten() {
            if run.target.ctrl.same_connection(ctrl) && block.is_none_or(|id| run.block.get().is_none_or(|b| b == id)) {
                run.cancel(CHANGED.into());
            }
        }
    }

    pub(crate) fn event(&self, ctrl: &ControlClient, seq: u64, event: &ControlEvent) -> bool {
        let mut changed = false;
        for run in self.slots.iter().flatten().filter(|r| r.target.ctrl.same_connection(ctrl)) {
            let matches = |s: &str, b: &str| s == run.target.session && run.block.get().is_some_and(|id| id == b);
            match event {
                ControlEvent::SessionDestroyed { session_id } if *session_id == run.target.session => run.cancel(CHANGED.into()),
                ControlEvent::BlockClosed { session_id, block_id, .. } if matches(session_id, block_id) => run.cancel(UNAVAILABLE.into()),
                ControlEvent::BlockOwnerChanged { session_id, block_id, owner } if matches(session_id, block_id) && owner.as_deref() != ctrl.client_id() => run.cancel(LOST.into()),
                ControlEvent::BlockAvailabilityChanged { session_id, block_id, availability } if matches(session_id, block_id) && availability.as_ref().is_some_and(|a| !a.is_ready()) => {
                    run.cancel(UNAVAILABLE.into())
                }
                ControlEvent::BlockCreatorsChanged { .. } | ControlEvent::PluginsChanged { .. } => run.cancel(CHANGED.into()),
                ControlEvent::BlockEvent { session_id, block_id, creator_name, name, payload } if creator_name == CREATOR && name == "status_changed" && matches(session_id, block_id) => {
                    match serde_json::from_value::<AudioStatus>(payload.clone()) {
                        Ok(status) => run.update(seq, status),
                        Err(_) => run.cancel(UNAVAILABLE.into()),
                    }
                }
                _ => continue,
            }
            changed = true;
        }
        changed
    }
}

struct Run {
    target: Target,
    device: Device,
    block: OnceLock<String>,
    status: watch::Sender<Option<(u64, AudioStatus)>>,
    stop: watch::Sender<Option<String>>,
    capture: CaptureStart,
    connected: AtomicBool,
    live: AtomicBool,
}

fn rpc_error(err: RexError) -> String {
    match err {
        RexError::Api(e) => match e.code.as_str() {
            "not_owner" => LOST.into(),
            "device_busy" => BUSY.into(),
            "device_unavailable" => UNAVAILABLE.into(),
            "forbidden" | "permission_denied" | "access_denied" => DENIED.into(),
            _ => clean(&e.message),
        },
        RexError::DataRejected(DataRejectReason::AlreadyConnected) => BUSY.into(),
        RexError::DataRejected(DataRejectReason::StreamUnavailable) => UNAVAILABLE.into(),
        _ => "Rex could not open the audio connection.".into(),
    }
}

// A source reported as streaming before we open a data channel belongs to an
// existing stream. Claiming a block must never interrupt that stream.
fn check_status(status: &AudioStatus, direction: Direction, client: &str, starting: bool) -> Result<bool, String> {
    if status.flavor != direction.short() {
        return Err(UNAVAILABLE.into());
    }
    if !status.ready {
        if starting && !status.problems.is_empty() && status.problems.iter().all(|p| p.code == "starting") {
            return Ok(false);
        }
        return Err(status.problems.first().map(|p| clean(&p.message)).filter(|s| !s.is_empty()).unwrap_or_else(|| UNAVAILABLE.into()));
    }
    let source = status.source.as_ref().filter(|s| s.client_id == client).ok_or(LOST)?;
    if starting && source.streaming {
        return Err(BUSY.into());
    }
    if status.backend.is_empty() || status.backend == "none" {
        return Err(UNAVAILABLE.into());
    }
    Ok(true)
}

fn existing<'a>(blocks: &'a [ListedBlock], direction: Direction, host: Option<&str>, client: &str) -> Result<Option<&'a ListedBlock>, String> {
    for block in blocks.iter().filter(|b| b.creator_name == CREATOR && b.flavor == direction.flavor()) {
        if block.host.is_some() || (!block.host_id.is_empty() && Some(block.host_id.as_str()) != host) {
            continue;
        }
        if block.availability.as_ref().is_some_and(|a| !a.is_ready()) {
            return Err(UNAVAILABLE.into());
        }
        if block.window_id.is_some() || block.placement.as_deref().is_some_and(|p| p != "detached") || block.owner.as_deref().is_some_and(|owner| owner != client) {
            return Err(BUSY.into());
        }
        if block.block_id.as_deref().is_none_or(str::is_empty) {
            return Err(UNAVAILABLE.into());
        }
        return Ok(Some(block));
    }
    Ok(None)
}

impl Run {
    fn new(target: Target, device: Device) -> Self {
        Self {
            target,
            device,
            block: OnceLock::new(),
            status: watch::channel(None).0,
            stop: watch::channel(None).0,
            capture: CaptureStart::default(),
            connected: AtomicBool::new(false),
            live: AtomicBool::new(false),
        }
    }

    fn cancel(&self, message: String) {
        self.capture.cancel();
        self.stop.send_if_modified(|previous| {
            if previous.is_some() {
                return false;
            }
            *previous = Some(message);
            true
        });
    }

    fn update(&self, seq: u64, status: AudioStatus) {
        let mut ended = false;
        let changed = self.status.send_if_modified(|old| {
            if old.as_ref().is_some_and(|(n, _)| *n > seq) {
                return false;
            }
            // An idle source is normal while connecting. Once the server has
            // confirmed a stream, losing that stream ends the local grant.
            ended = old.as_ref().is_some_and(|(_, s)| s.source.as_ref().is_some_and(|source| source.streaming)) && status.source.as_ref().is_some_and(|source| !source.streaming);
            *old = Some((seq, status));
            true
        });
        if changed && let Some((_, status)) = self.status.borrow().as_ref() {
            if status.source.as_ref().is_some_and(|s| Some(s.client_id.as_str()) != self.target.ctrl.client_id()) {
                self.cancel(LOST.into());
            } else if self.connected.load(Ordering::Acquire)
                && let Err(reason) = check_status(status, self.target.direction, self.target.ctrl.client_id().unwrap_or_default(), false)
            {
                self.cancel(reason);
            } else if ended {
                self.cancel("The host stopped the audio stream.".into());
            }
        }
    }

    async fn open(&self, release: &mut bool) -> Result<olo_rex_client::BytesDataStream<olo_rex_client::RexStream>, String> {
        let Target { ctrl, session, direction, endpoint, protocol, .. } = &self.target;
        let client = ctrl.client_id().ok_or(DENIED)?;
        let listing = ctrl.session_list_blocks(session).await.map_err(rpc_error)?.payload;
        let found = existing(&listing.blocks, *direction, ctrl.capabilities().host_id().as_deref(), client)?;
        let id = if let Some(block) = found {
            block.block_id.clone().ok_or(UNAVAILABLE)?
        } else {
            let result = ctrl.session_new_block(session, direction.flavor(), None, None).await.map_err(rpc_error)?;
            result.payload["block_id"].as_str().filter(|id| !id.is_empty()).ok_or(UNAVAILABLE)?.to_owned()
        };
        let id = self.block.get_or_init(|| id);
        *release = found.is_none_or(|b| b.owner.is_none());
        let claim = ctrl.session_claim_blocks(session, std::slice::from_ref(id), false).await.map_err(rpc_error)?.payload;
        let claimed = &claim["blocks"][0];
        if claimed["block_id"].as_str() != Some(id) || claimed["owner"].as_str() != Some(client) {
            // A request can leave this client in line behind a new owner.
            // Disowning leaves that line without affecting the owner.
            *release = true;
            return Err(BUSY.into());
        }
        let status = ctrl.audio_status(session, id).await.map_err(rpc_error)?;
        self.update(status.seq, status.payload);
        let mut statuses = self.status.subscribe();
        loop {
            let ready = {
                let status = statuses.borrow_and_update();
                let (_, status) = status.as_ref().ok_or(UNAVAILABLE)?;
                check_status(status, *direction, client, true)?
            };
            if ready {
                break;
            }
            statuses.changed().await.map_err(|_| CHANGED)?;
        }
        let (stream, header) = endpoint.connect_stream().await.map_err(rpc_error)?;
        let ticket = ctrl.data_connect(session, id, "audio", protocol).await.map_err(rpc_error)?.payload;
        olo_rex_client::BytesDataStream::connect_audio(stream, &header, protocol, &ticket.ticket, endpoint.account()).await.map_err(rpc_error)
    }

    async fn cancelled(&self) {
        let mut stopped = self.stop.subscribe();
        let _ = stopped.wait_for(|s| s.is_some()).await;
    }

    async fn serve(self: Arc<Self>, hub: Weak<RexHub>) {
        let mut release = false;
        let result = tokio::select! {
            biased;
            _ = self.cancelled() => Ok(()),
            _ = self.target.ctrl.disconnected() => Err(CHANGED.to_owned()),
            result = tokio::time::timeout(Duration::from_secs(15), self.open(&mut release)) =>
                match result {
                    Ok(Ok(mut stream)) => {
                        let played = self.stream(&mut stream, &hub).await;
                        self.capture.cancel();
                        let _ = tokio::time::timeout(Duration::from_secs(1), stream.finish_write()).await;
                        played
                    }
                    Ok(Err(message)) => Err(message),
                    Err(_) => Err("The host’s audio device did not become ready.".into()),
                }
        };
        // Disowning can immediately announce a new owner. Keep the original
        // reason for stopping, including a host driver's explanation.
        self.cancel(result.err().unwrap_or_default());
        if release
            && let Some(block) = self.block.get()
            && !self.target.ctrl.is_closed()
        {
            let _ = tokio::time::timeout(Duration::from_secs(3), self.target.ctrl.session_disown_block(&self.target.session, block)).await;
        }
        let Some(hub) = hub.upgrade() else { return };
        {
            let mut state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(host) = state.hosts.get_mut(&self.target.host) else { return };
            let slot = &mut host.audio.slots[self.target.direction as usize];
            if !slot.as_ref().is_some_and(|r| Arc::ptr_eq(r, &self)) {
                return;
            }
            *slot = None;
        }
        let message = self.stop.borrow().clone().filter(|s| !s.is_empty());
        hub.audio_notice(message);
    }

    async fn stream(&self, stream: &mut olo_rex_client::BytesDataStream<olo_rex_client::RexStream>, hub: &Weak<RexHub>) -> Result<(), String> {
        let pump = async {
            self.connected.store(true, Ordering::Release);
            {
                let status = self.status.borrow();
                let (_, status) = status.as_ref().ok_or(UNAVAILABLE)?;
                check_status(status, self.target.direction, self.target.ctrl.client_id().unwrap_or_default(), false)?;
            }
            pcm::pump(stream, self.target.protocol, self.device.name.clone(), self.capture.clone(), || {
                self.live.store(true, Ordering::Release);
                if let Some(hub) = hub.upgrade() {
                    hub.audio_notice(None);
                }
            })
            .await
        };
        tokio::select! {
            biased;
            _ = self.cancelled() => Ok(()),
            _ = self.target.ctrl.disconnected() => Err(CHANGED.to_owned()),
            result = pump => result,
        }
    }
}
