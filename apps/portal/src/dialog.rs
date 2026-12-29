//! A share can keep the portal alive after its display thread ends.
//! The portal still owns the bus, sessions and PipeWire nodes. For each
//! new question it starts its own image with one window and a private
//! socket. Losing either end cancels the question.

use std::{
    ffi::OsString,
    fs,
    io::{self, Read, Write},
    net::Shutdown,
    os::{
        fd::{AsFd, AsRawFd, OwnedFd},
        unix::{fs::MetadataExt, net::UnixStream},
    },
    process::Command,
    sync::Arc,
    thread,
    time::Duration,
};

use async_channel::{Receiver, Sender};
use olo_kit::file_panel::{Choice, Filter};
use serde::{Deserialize, Serialize, de::DeserializeOwned};

use crate::{Portal, access, chooser, files, picker, portal::ToUi, print, shortcuts, wallpaper};

pub const ARG: &str = "--portal-dialog";
// Each concurrent question needs a separate process while the share lasts.
pub const MAX_OPEN: usize = 16;
const LIMIT: usize = 16 * 1024 * 1024;
const DELIVERY: Duration = Duration::from_secs(15);

type Choices = Vec<(String, String)>;
type Offers = Vec<chooser::Offer>;

// The request handle and its reply channel stay in the parent. Keep file
// names as OS strings so a non-UTF-8 name survives the round trip.
#[derive(Serialize, Deserialize)]
enum Question {
    Pick {
        app: String,
        types: u32,
        control: u32,
    },
    Access {
        title: String,
        subtitle: String,
        body: String,
        deny: String,
        grant: String,
        remote_control: bool,
        icon: String,
        choices: Vec<access::Choice>,
    },
    Files {
        app: String,
        title: String,
        purpose: files::Purpose,
        folder: Option<OsString>,
        at_file: bool,
        name: String,
        filters: Vec<(String, Vec<String>, Vec<String>)>,
        current: usize,
        multiple: bool,
        choices: Vec<(String, String, Choices, String)>,
    },
    Choose {
        what: String,
        offers: Offers,
        last: String,
    },
    Wallpaper {
        app: String,
        picture: OsString,
    },
    Shortcuts {
        app: String,
        rows: Vec<(shortcuts::Wanted, bool)>,
    },
    Print {
        title: String,
    },
}

#[derive(Serialize, Deserialize)]
enum Answer {
    Pick(Option<Vec<String>>),
    Access(Option<Choices>),
    Files(Option<(Vec<OsString>, Option<usize>, Choices)>),
    Choose(Option<chooser::Offer>),
    Wallpaper(bool),
    Shortcuts(bool),
    Print(Option<(Option<String>, u32, Option<(u32, u32)>, String)>),
}

struct Packet(Vec<u8>);

impl Write for Packet {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.len() > LIMIT - self.0.len() {
            return Err(io::ErrorKind::InvalidData.into());
        }
        self.0.write(bytes)
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn send(mut socket: &UnixStream, value: &impl Serialize) -> io::Result<()> {
    let mut packet = Packet(Vec::new());
    serde_json::to_writer(&mut packet, value)?;
    let Packet(bytes) = packet;
    socket.write_all(&(bytes.len() as u32).to_le_bytes())?;
    socket.write_all(&bytes)
}

fn receive<T: DeserializeOwned>(mut socket: &UnixStream) -> io::Result<T> {
    let mut size = [0; 4];
    socket.read_exact(&mut size)?;
    let size = u32::from_le_bytes(size) as usize;
    if size > LIMIT {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut bytes = vec![0; size];
    socket.read_exact(&mut bytes)?;
    Ok(serde_json::from_slice(&bytes)?)
}

pub struct Open {
    socket: Arc<UnixStream>,
    updates: Sender<Offers>,
}

impl Open {
    pub fn close(&self) {
        self.updates.close();
        let _ = self.socket.shutdown(Shutdown::Both);
    }

    pub fn is_open(&self) -> bool {
        !self.updates.is_closed()
    }

    pub fn offers(&self, offers: Offers) {
        // Each update replaces the entire list.
        let _ = self.updates.force_send(offers);
    }
}

pub fn open(message: ToUi) -> io::Result<(String, Open)> {
    let request = match &message {
        ToUi::Pick(a) => &a.request,
        ToUi::Access(a) => &a.request,
        ToUi::Files(a) => &a.request,
        ToUi::Choose(a) => &a.request,
        ToUi::Wallpaper(a) => &a.request,
        ToUi::Shortcuts(a) => &a.request,
        ToUi::Print(a) => &a.request,
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    }
    .clone();
    let (socket, child) = UnixStream::pair()?;
    let socket = Arc::new(socket);
    let (updates, changes) = async_channel::bounded(1);
    let window = Open { socket: socket.clone(), updates: updates.clone() };
    thread::Builder::new().name("portal-dialog".into()).spawn(move || {
        let result = show(&socket, child, &changes, message, &updates);
        if updates.close()
            && let Err(e) = result
        {
            tracing::warn!("portal: the dialog could not answer: {e}");
        }
    })?;
    Ok((request, window))
}

fn show(socket: &Arc<UnixStream>, peer: UnixStream, changes: &Receiver<Offers>, message: ToUi, updates: &Sender<Offers>) -> io::Result<()> {
    use Question as Q;
    if updates.is_closed() {
        return Ok(());
    }
    // Keep the reply sender until this particular child answers.
    let (parent, question) = match &message {
        ToUi::Pick(a) => (&a.parent, Q::Pick { app: a.app.clone(), types: a.types, control: a.control }),
        ToUi::Access(a) => (
            &a.parent,
            Q::Access {
                title: a.title.clone(),
                subtitle: a.subtitle.clone(),
                body: a.body.clone(),
                deny: a.deny.clone(),
                grant: a.grant.clone(),
                remote_control: a.remote_control,
                icon: a.icon.clone(),
                choices: a.choices.clone(),
            },
        ),
        ToUi::Files(a) => (
            &a.parent,
            Q::Files {
                app: a.app.clone(),
                title: a.title.clone(),
                purpose: a.purpose,
                folder: a.folder.clone().map(Into::into),
                at_file: a.at_file,
                name: a.name.clone(),
                filters: a.filters.iter().map(|f| (f.name.clone(), f.globs.clone(), f.types.clone())).collect(),
                current: a.current,
                multiple: a.multiple,
                choices: a.choices.iter().map(|c| (c.id.clone(), c.label.clone(), c.options.clone(), c.value.clone())).collect(),
            },
        ),
        ToUi::Choose(a) => (&a.parent, Q::Choose { what: a.what.clone(), offers: a.offers.clone(), last: a.last.clone() }),
        ToUi::Wallpaper(a) => (&a.parent, Q::Wallpaper { app: a.app.clone(), picture: a.picture.clone().into() }),
        ToUi::Shortcuts(a) => (&a.parent, Q::Shortcuts { app: a.app.clone(), rows: a.rows.clone() }),
        ToUi::Print(a) => (&a.parent, Q::Print { title: a.title.clone() }),
        _ => return Err(io::ErrorKind::InvalidInput.into()),
    };
    socket.set_write_timeout(Some(DELIVERY))?;
    socket.set_read_timeout(Some(DELIVERY))?;
    let mut child = Command::new("/proc/self/exe").arg(ARG).stdin(OwnedFd::from(peer)).spawn()?;
    let result: io::Result<Answer> = (|| {
        send(socket, &(parent, question))?;
        // A stuck launch cannot leave a request waiting forever. Once the
        // window is up, the person can take as long as they need.
        receive::<()>(socket)?;
        socket.set_read_timeout(None)?;
        if matches!(message, ToUi::Choose(_)) {
            let pipe = socket.clone();
            let changes = changes.clone();
            thread::Builder::new().name("portal-offers".into()).spawn(move || {
                while let Ok(offers) = changes.recv_blocking() {
                    if send(&pipe, &offers).is_err() {
                        let _ = pipe.shutdown(Shutdown::Both);
                        break;
                    }
                }
            })?;
        }
        let answer = receive::<Answer>(socket)?;
        // The child keeps the socket on stdin until exit. Cancellation
        // interrupts this wait too, even if the child has stopped running.
        socket.set_read_timeout(Some(DELIVERY))?;
        if socket.as_ref().read(&mut [0])? != 0 {
            return Err(io::ErrorKind::InvalidData.into());
        }
        Ok(answer)
    })();
    if result.is_err() || updates.is_closed() {
        let _ = child.kill();
    }
    let status = child.wait()?;
    let answer = result?;
    // Exactly one of Request.Close and this answer can close the channel.
    if !status.success() || !updates.close() {
        return Ok(());
    }
    match (message, answer) {
        (ToUi::Pick(a), Answer::Pick(v)) => _ = a.reply.try_send(v),
        (ToUi::Access(a), Answer::Access(v)) => _ = a.reply.try_send(v),
        (ToUi::Choose(a), Answer::Choose(v)) => _ = a.reply.try_send(v),
        (ToUi::Wallpaper(a), Answer::Wallpaper(v)) => _ = a.reply.try_send(v),
        (ToUi::Shortcuts(a), Answer::Shortcuts(v)) => _ = a.reply.try_send(v),
        (ToUi::Files(a), Answer::Files(v)) => {
            _ = a.reply.try_send(v.map(|(paths, filter, choices)| files::Chosen { paths: paths.into_iter().map(Into::into).collect(), filter, choices }));
        }
        (ToUi::Print(a), Answer::Print(v)) => {
            _ = a.reply.try_send(v.and_then(|(printer, copies, pages, pwg)| Some(olo_print::panel::Choice { printer, copies, pages, paper: olo_print::paper(&pwg)? })));
        }
        _ => return Err(io::ErrorKind::InvalidData.into()),
    }
    Ok(())
}

/// Only the portal that created the socket can start this window.
fn from_parent() -> io::Result<UnixStream> {
    let socket = UnixStream::from(io::stdin().as_fd().try_clone_to_owned()?);
    let mut peer = libc::ucred { pid: 0, uid: 0, gid: 0 };
    let mut len = std::mem::size_of_val(&peer) as libc::socklen_t;
    // SAFETY: peer and len are live for the call. The cloned socket and
    // the original descriptor must both close on exec.
    let valid = unsafe {
        libc::getsockopt(socket.as_raw_fd(), libc::SOL_SOCKET, libc::SO_PEERCRED, (&raw mut peer).cast(), &mut len) == 0
            && peer.pid > 1
            && peer.pid == libc::getppid()
            && peer.uid == libc::getuid()
            && libc::fcntl(libc::STDIN_FILENO, libc::F_SETFD, libc::FD_CLOEXEC) == 0
    };
    if !valid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    let parent = fs::metadata(format!("/proc/{}/exe", peer.pid))?;
    let here = fs::metadata("/proc/self/exe")?;
    // SAFETY: getppid takes no arguments. Check again after looking up the pid.
    if (parent.dev(), parent.ino()) != (here.dev(), here.ino()) || unsafe { libc::getppid() } != peer.pid {
        return Err(io::ErrorKind::PermissionDenied.into());
    }
    Ok(socket)
}

type ResultOfDialog = Box<dyn FnOnce() -> Option<Answer>>;

fn ask<T: 'static>(make: impl FnOnce(Sender<T>) -> ToUi, answer: impl FnOnce(T) -> Answer + 'static) -> (ToUi, ResultOfDialog) {
    let (reply, receive) = async_channel::bounded(1);
    (make(reply), Box::new(move || receive.try_recv().ok().map(answer)))
}

pub fn run() -> io::Result<()> {
    use Question as Q;
    let socket = from_parent()?;
    socket.set_read_timeout(Some(DELIVERY))?;
    let (parent, question): (String, Question) = receive(&socket)?;
    socket.set_read_timeout(None)?;
    socket.set_write_timeout(Some(DELIVERY))?;
    let request = String::new();
    let (message, answer) = match question {
        Q::Pick { app, types, control } => ask(|reply| ToUi::Pick(picker::Ask { request, parent, app, types, control, reply }), Answer::Pick),
        Q::Access { title, subtitle, body, deny, grant, remote_control, icon, choices } => {
            ask(|reply| ToUi::Access(access::Ask { request, parent, title, subtitle, body, deny, grant, remote_control, icon, choices, reply }), Answer::Access)
        }
        Q::Files { app, title, purpose, folder, at_file, name, filters, current, multiple, choices } => {
            let folder = folder.map(Into::into);
            let filters = filters.into_iter().map(|(name, globs, types)| Filter { name, globs, types }).collect();
            let choices = choices.into_iter().map(|(id, label, options, value)| Choice { id, label, options, value }).collect();
            ask(
                |reply| ToUi::Files(files::Ask { request, parent, app, title, purpose, folder, at_file, name, filters, current, multiple, choices, reply }),
                |v| Answer::Files(v.map(|c| (c.paths.into_iter().map(Into::into).collect(), c.filter, c.choices))),
            )
        }
        Q::Choose { what, offers, last } => ask(|reply| ToUi::Choose(chooser::Ask { request, parent, what, offers, last, reply }), Answer::Choose),
        Q::Wallpaper { app, picture } => ask(|reply| ToUi::Wallpaper(wallpaper::Ask { request, parent, app, picture: picture.into(), reply }), Answer::Wallpaper),
        Q::Shortcuts { app, rows } => ask(|reply| ToUi::Shortcuts(shortcuts::Ask { request, parent, app, rows, reply }), Answer::Shortcuts),
        Q::Print { title } => ask(|reply| ToUi::Print(print::Ask { request, parent, title, reply }), |v| Answer::Print(v.map(|c| (c.printer, c.copies, c.pages, c.paper.pwg.into())))),
    };
    let input = socket.try_clone()?;
    // This copy serves one question. Never replay it on another reload.
    olo_kit::on_upgrade(|_| std::process::exit(0));
    olo_kit::run(crate::APP_ID, move |app| {
        let mut portal = Portal::default();
        portal.message(Box::new(message));
        olo_kit::message_handler(app, move |m, _| portal.message(m));
        let proxy = olo_kit::proxy();
        let started = thread::Builder::new().name("portal-parent".into()).spawn(move || {
            if send(&input, &()).is_ok() {
                while let Ok(offers) = receive::<Offers>(&input) {
                    proxy.send(ToUi::Offers(String::new(), offers));
                }
            }
            olo_kit::quit();
        });
        if started.is_err() {
            olo_kit::quit();
        }
    });
    if let Some(answer) = answer() {
        send(&socket, &answer)?;
    }
    Ok(())
}
