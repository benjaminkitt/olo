//! What Preferences' windows of a host ask of this app, and the pages
//! they are drawn from: a far host's account made ready for agents, its
//! agent settings against this computer's, the person's repositories, a
//! host being added and set up, and an account moved to another host.
//!
//! They were windows of the app's own until 2026-12-02 (Ben: "all the
//! host management etc for olo rex client should have moved under
//! preferences too everything should be in there"). The app still holds
//! what each is of and does the work (`account`, `carry`, `setup`,
//! `moving`, the hub's repositories); Preferences shows it
//! (`olo-rex-panels` has the records and draws them) and asks over the
//! manage socket (`manage::Asked`), on the app's own thread.
//!
//! A command of the app's that opened one of those windows sets what it
//! is of here, then opens Preferences at it (`open_*`): what the command
//! did is done whether or not Preferences comes up to show it.

use std::sync::Arc;

use olo_rex_panels::{
    account_panel::{AccountAction, AccountDo},
    carry::CarryAsk,
    move_panel::MoveDo,
    repos_panel::ReposAsk,
    setup_panel::{SetupAsk, SetupDo},
};
use olo_sync::Mutex;
use serde_json::Value;

use crate::hub::RexHub;

/// How an ask went, where it can be refused: a title, and why.
pub type Went = Result<(), (String, Option<String>)>;

/// The demo's stage for one of these windows, where the demo is set to
/// show one (`OLO_REX_DEMO_SETUP=STAGE` and its like). `@FILE`: the
/// stage named in that file, read each time it is asked for, so that
/// one run of the demo shows them all (`tools/dev/rex-pages`, the
/// pictures). None outside the demo.
pub fn demo_stage(var: &str) -> Option<String> {
    if !crate::server::demo_mode() {
        return None;
    }
    let stage = std::env::var(var).ok()?;
    let stage = match stage.strip_prefix('@') {
        Some(file) => std::fs::read_to_string(file).unwrap_or_default().trim().to_owned(),
        None => stage.trim().to_owned(),
    };
    (!stage.is_empty()).then_some(stage)
}

/// The name the far host `key` goes by; none for this computer, and for
/// a host the hub doesn't have.
fn far_name(hub: &RexHub, key: &str) -> Option<String> {
    hub.state.lock().unwrap_or_else(|e| e.into_inner()).hosts.get(key).filter(|h| !h.is_local).map(|h| h.label.clone())
}

fn said<T: serde::Serialize>(page: Option<T>) -> Value {
    page.and_then(|page| serde_json::to_value(page).ok()).unwrap_or_default()
}

// ---- A host's account

/// The `account` page: what it is of and at, and how its host stands.
/// Null while it is of no host, or the host is gone.
pub fn account_page(hub: &RexHub) -> Value {
    said(crate::account::current().and_then(|shown| {
        let st = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        if st.hosts.get(&shown.key)?.host_instance_id != shown.host_instance_id {
            return None;
        }
        let stands = st.host_stands(&shown.key)?;
        Some(olo_rex_panels::account::Page { shown, stands })
    }))
}

/// The account's page is of the host `key` from now (the host is asked
/// how its account stands); of none: let go of, unless something is
/// being done there, which goes on to its end. False where `key` is no
/// far host of the hub's.
pub fn show_account(hub: &Arc<RexHub>, key: Option<&str>) -> bool {
    match key {
        None => crate::account::close(),
        Some(key) if !crate::account::open(hub, key) => return false,
        Some(_) => {}
    }
    crate::manage::changed();
    true
}

/// Opens the account of the host `key`, in Preferences. (Not for this
/// computer.)
pub fn open_account(hub: &Arc<RexHub>, key: &str) -> bool {
    if !show_account(hub, Some(key)) {
        return false;
    }
    crate::alternate::open_settings(&format!("rex/{}", olo_rex_manage::host_tab(key, Some("account"))));
    true
}

/// What a button of the account's page asks, done.
pub fn account_do(hub: &Arc<RexHub>, what: AccountDo) -> Went {
    match what {
        AccountDo::RunOn { host, host_instance_id, items } => return run_on(hub, &host, host_instance_id, &items),
        AccountDo::Window(window) => hub.set_sessions_window(window),
        AccountDo::Repos => crate::alternate::open_settings("rex/repos"),
        AccountDo::OnHost { host, host_instance_id, action } => {
            let accepted = match action {
                AccountAction::RemoveSkill => crate::account::remove_skill(hub, &host, host_instance_id),
                AccountAction::Stop => crate::account::stop_for(hub, &host, host_instance_id),
                AccountAction::Check => crate::account::check_for(hub, &host, host_instance_id),
                // These commands take the key directly. Never look up a
                // new target after checking the account.
                _ if !crate::account::selected(&host, host_instance_id) => false,
                AccountAction::Connect => hub
                    .connect_host_checked(&host, |state| state.hosts.get(&host).filter(|h| !h.is_local && h.host_instance_id == host_instance_id).map(|_| ()).ok_or_else(|| account_changed().0))
                    .is_ok(),
                AccountAction::Carry => return open_carry(hub, &host, Some(host_instance_id)),
                AccountAction::Host => {
                    crate::alternate::open_settings(&format!("rex/{}", olo_rex_manage::host_tab(&host, None)));
                    true
                }
            };
            if !accepted {
                return Err(account_changed());
            }
        }
        // An older client did not identify a single account.
        AccountDo::Run(_) | AccountDo::RemoveSkill | AccountDo::Stop | AccountDo::Check | AccountDo::Connect | AccountDo::Carry | AccountDo::Host => return Err(account_changed()),
    }
    Ok(())
}

pub(crate) fn account_changed() -> (String, Option<String>) {
    (olo_kit::words::tr("The host or its connection changed. Choose the host again.").into(), None)
}

fn run_on(hub: &Arc<RexHub>, host: &str, instance: u64, items: &[crate::account::Item]) -> Went {
    crate::account::run_on(hub, items, host, instance).then_some(()).ok_or_else(account_changed)
}

// ---- A host's agent settings

/// The `carry` page: this computer's agent settings against a host's.
/// Null while it is of no host.
pub fn carry_page() -> Value {
    said(crate::carry::current().map(|shown| shown.page()))
}

/// Closing a comparison cancels its read. Keep a write visible until
/// its result is known, even when another host is requested.
pub fn show_carry(hub: &Arc<RexHub>, key: Option<&str>) -> Went {
    if let Some(key) = key {
        return crate::carry::open(hub, key, None);
    }
    crate::carry::close();
    crate::manage::changed();
    Ok(())
}

/// Opens the agent settings of the host `key`, in Preferences.
pub fn open_carry(hub: &Arc<RexHub>, key: &str, expected: Option<u64>) -> Went {
    // Let the visible Preferences window request its own switch. The
    // direct route cannot know which socket belongs to that window.
    if let Some((other, instance)) = crate::carry::comparison()
        && other != key
        && crate::manage::carry_shown(&other, instance)
    {
        let state = hub.state.lock().unwrap_or_else(|e| e.into_inner());
        if !state.hosts.get(key).is_some_and(|h| !h.is_local && expected.is_none_or(|id| h.host_instance_id == id)) {
            return Err(account_changed());
        }
    } else {
        crate::carry::open(hub, key, expected)?;
        crate::manage::carry_opened();
    }
    crate::alternate::open_settings(&format!("rex/{}", olo_rex_manage::host_tab(key, Some("carry"))));
    Ok(())
}

/// What the page asks, done.
pub fn carry_ask(hub: &Arc<RexHub>, host: &str, instance: u64, what: CarryAsk) -> Went {
    if host.is_empty() || instance == 0 {
        return Err(account_changed());
    }
    if !matches!(what, CarryAsk::Tab(_) | CarryAsk::SetPreviewResult(_))
        && let Some(why) = crate::carry::blocked(host, instance, matches!(what, CarryAsk::Apply))
    {
        return Err(why);
    }
    let accepted = match what {
        CarryAsk::Tab(tab) => crate::carry::edit(host, instance, |shown| shown.tab = tab.min(1)),
        CarryAsk::Check => crate::carry::check(hub, host, instance),
        CarryAsk::SetChoice { ids, choice } => crate::carry::edit(host, instance, |shown| shown.set_choices_for(&ids, choice)),
        CarryAsk::SetRemember { ids, remember } => crate::carry::edit(host, instance, |shown| shown.set_remember_for(&ids, remember)),
        CarryAsk::SetPreviewResult(result) => crate::carry::edit(host, instance, |shown| shown.preview_result = result),
        CarryAsk::Apply => crate::carry::apply(hub, host, instance),
        CarryAsk::Forget { items } => crate::carry::forget_from_page(hub, host, instance, items.as_deref()),
    };
    accepted.then_some(()).ok_or_else(account_changed)
}

// ---- The person's repositories

/// The `repos` page.
pub fn repos_page(hub: &RexHub) -> Value {
    said(Some(olo_rex_panels::repos_panel::Page { repos: hub.state.lock().unwrap_or_else(|e| e.into_inner()).repos.clone() }))
}

/// What the page asks, done. A list with a repository that won't do
/// (no address, a folder another has) is refused whole, and why.
pub fn repos_ask(hub: &Arc<RexHub>, what: ReposAsk) -> Went {
    match what {
        ReposAsk::Set(repos) => {
            for (i, repo) in repos.iter().enumerate() {
                let others: Vec<_> = repos.iter().enumerate().filter(|(j, _)| *j != i).map(|(_, other)| other.clone()).collect();
                if let Some(why) = olo_rex_panels::repos_panel::wrong(repo, &others) {
                    return Err((olo_kit::words::tr("Couldn’t keep the repositories").into(), Some(why)));
                }
            }
            hub.set_repos(repos);
            // (The account's host is asked again how they stand there.)
            crate::account::check(hub);
        }
        ReposAsk::CloneOn { host, host_instance_id } => return run_on(hub, &host, host_instance_id, &[crate::account::Item::Repos]),
        ReposAsk::Clone => return Err(account_changed()),
    }
    Ok(())
}

// ---- A host added, and set up

/// The `setup` page: the host being set up. Null while none is.
pub fn setup_page() -> Value {
    said(crate::setup::current())
}

/// What the Add Host window asks, done.
pub fn setup_ask(hub: &Arc<RexHub>, what: SetupAsk) -> Went {
    match what {
        SetupAsk::Begin { name, address, mode, set_up } => return begin(hub, name.trim(), address.trim(), mode, set_up),
        SetupAsk::Do(SetupDo::Back) => crate::setup::back(),
        SetupAsk::Do(SetupDo::Go) => crate::setup::go(hub),
        SetupAsk::Do(SetupDo::Again) => crate::setup::again(hub),
        SetupAsk::Do(SetupDo::Stop) => crate::setup::stop(),
        // (As DiskBackup opens it: the app that runs takes the launch, and comes to the front.)
        SetupAsk::Do(SetupDo::OpenPasswords) => {
            if !crate::setup::current().is_some_and(|setup| setup.passwords_target().is_some()) {
                return Err(account_changed());
            }
            let _ = olo_xdg::spawn_detached("olo-passwords");
        }
        SetupAsk::Key(i) => crate::setup::choose_key(i),
    }
    Ok(())
}

/// Adds the host given: one reached over SSH is set up first, if that
/// is wanted (the `setup` page says how it goes, and it is added when
/// it is set up), and added at the address its kind of server is
/// reached at; any other is added as it is (to Preferences ▸ Rex's
/// hosts, as every host is) and connected to. It goes by the host in its
/// address where it was given no name.
fn begin(hub: &Arc<RexHub>, name: &str, address: &str, mode: olo_rex_client::ServerMode, set_up: bool) -> Went {
    use crate::setup::Address;
    let refused = |why: &'static str| Err((olo_kit::words::tr("Couldn’t add the host").to_owned(), Some(olo_kit::words::tr(why).to_owned())));
    let name = if name.is_empty() { crate::hub::host_name_from(address) } else { name.to_owned() };
    // (The demo's: a made-up host at a stage of being set up, whatever
    // was typed; nothing is connected to.)
    if let Some(stage) = demo_stage("OLO_REX_DEMO_SETUP") {
        crate::setup::show_demo(&stage);
        crate::ui::setup_changed();
        return Ok(());
    }
    let endpoint = match crate::setup::address(address) {
        Address::Empty => return refused("A host needs an address."),
        Address::Unfit(why) => return refused(why),
        Address::Other => address.to_owned(),
        Address::Ssh(target) if set_up => {
            crate::setup::begin(hub, name, target, mode);
            return Ok(());
        }
        Address::Ssh(target) => olo_rex_client::provision::address(mode, &target),
    };
    hub.add_and_connect_host(format!("host-{}", uuid::Uuid::new_v4().simple()), name, endpoint, true);
    Ok(())
}

// ---- An account moved to another host

/// When the move last stood otherwise: Cancel comes where Continue and
/// Move were, so a press of it a double-click's time after is the second
/// click of a double-click on them, not a Cancel (Opus's design review,
/// 2026-11-25).
static MOVE_CHANGED_AT: Mutex<Option<std::time::Instant>> = Mutex::new(None);

/// The move under way stands otherwise.
pub fn move_changed() {
    *MOVE_CHANGED_AT.lock().unwrap_or_else(|e| e.into_inner()) = Some(std::time::Instant::now());
}

fn move_just_changed() -> bool {
    MOVE_CHANGED_AT.lock().unwrap_or_else(|e| e.into_inner()).is_some_and(|at| at.elapsed() < std::time::Duration::from_millis(500))
}

/// The `move` page: the move under way. Null while there is none.
pub fn move_page() -> Value {
    said(crate::moving::current())
}

/// A move of the account on the host `key` is begun, where none is
/// under way (the one under way is shown instead, whichever host it is
/// from); of none: a move that hasn't stopped the old host is given up
/// (one copying or switching goes on, and is there to show again).
/// False where no move is under way and `key` is no host an account
/// can be moved from.
pub fn show_move(hub: &Arc<RexHub>, key: Option<&str>) -> bool {
    match key {
        None => crate::moving::cancel(hub),
        Some(key) if crate::moving::current().is_none() => {
            // (The demo's: a made-up move at a stage; nothing is connected to.)
            match demo_stage("OLO_REX_DEMO_MOVE") {
                Some(stage) => {
                    crate::moving::show_demo(&stage);
                }
                None if far_name(hub, key).is_some() => crate::moving::begin(hub, key),
                None => {}
            }
            if crate::moving::current().is_none() {
                return false;
            }
        }
        Some(_) => {}
    }
    crate::ui::move_changed();
    true
}

/// Opens the move of the account on the host `key` (the move under way,
/// if there is one), in Preferences.
pub fn open_move(hub: &Arc<RexHub>, key: &str) {
    if show_move(hub, Some(key)) {
        crate::alternate::open_settings("rex/move");
    }
}

/// What a button of the move's page asks, done.
pub fn move_do(hub: &Arc<RexHub>, what: MoveDo) {
    use crate::moving::Stage;
    match what {
        MoveDo::Pick(i) => crate::moving::pick(i),
        MoveDo::Choose => {
            let chosen = match crate::moving::current().map(|m| m.stage) {
                Some(crate::moving::Stage::Choosing { chosen, .. }) => chosen,
                _ => 0,
            };
            crate::moving::choose(hub, chosen);
        }
        MoveDo::VarTmp(on) => crate::moving::choose_option(Some(on), None),
        MoveDo::Cache(on) => crate::moving::choose_option(None, Some(on)),
        MoveDo::Go => crate::moving::go(hub),
        MoveDo::GoBack => crate::moving::go_back(hub),
        // (No other host to move to: Add Host, this move given up.)
        MoveDo::AddHost => {
            if crate::moving::cancel_if(hub, |stage| matches!(stage, Stage::Choosing { choices, .. } if choices.is_empty())).is_some() {
                crate::alternate::open_settings("rex/add-host");
            }
        }
        // (Refused: the move given up, begun again for another host;
        // nothing was changed on either.)
        MoveDo::Rechoose => {
            if let Some(source) = crate::moving::cancel_if(hub, |stage| matches!(stage, Stage::Refused { more: true, .. })) {
                crate::moving::begin(hub, &source);
            }
        }
        MoveDo::Cancel if move_just_changed() => {}
        MoveDo::Cancel => {
            crate::moving::cancel_if(hub, |stage| {
                matches!(stage, Stage::Choosing { .. } | Stage::Looking { .. } | Stage::Confirm { .. } | Stage::Copying { .. } | Stage::Failed { stopped: false, .. })
            });
        }
        MoveDo::Close => {
            crate::moving::cancel_if(hub, |stage| {
                matches!(stage, Stage::Choosing { choices, .. } if choices.is_empty()) || matches!(stage, Stage::Refused { .. } | Stage::Done { .. } | Stage::WentBack { .. })
            });
        }
    }
}
