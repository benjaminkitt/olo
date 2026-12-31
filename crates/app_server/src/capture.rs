//! Screen capture for programs (ext-image-copy-capture). Each session a
//! client keeps is a `Cast`; a frame it asks for waits in `Captures` until
//! its output's next frame (`take`) and is drawn then only if the screen
//! changed since the session's last one (its own damage tracker; the first
//! frame comes at once), so a still screen costs nothing. A frame in a
//! dmabuf (what Olo's portal gives) is drawn straight into it on the GPU
//! and told ready once the GPU is done, with nothing read back on the
//! loop. A shared-memory frame is drawn into the session's own texture
//! and read back as BGRA rows. The software renderer can put them straight
//! into a pool sealed against shrinking. Otherwise we map and copy them.
//! When the client returns one of its last three buffers, read only the
//! bounds of what that buffer missed and what the client damaged. Outside
//! programs never see the protocol (wlproxy hides it); Olo's portal reaches
//! it on the direct socket. A source is a screen, a window, or (Olo's own
//! protocol, `protocol`) one of a screen's workspaces, live though the
//! screen shows another.

use std::{
    collections::{HashMap, HashSet},
    time::Duration,
};

use smithay::{
    backend::{
        allocator::{Buffer as _, Fourcc, dmabuf::Dmabuf},
        renderer::{
            Bind, Color32F, ErasedContextId, ExportMem, ImportAll, ImportMem, Offscreen, Renderer, Texture, TextureMapping as _,
            damage::OutputDamageTracker,
            element::{Element, RenderElement},
            gles::GlesTexture,
            sync::SyncPoint,
        },
    },
    output::{Output, OutputNoMode, WeakOutput},
    reexports::wayland_server::{Resource, backend::ObjectId, protocol::wl_shm},
    utils::{Buffer as BufferCoords, Physical, Rectangle, Size, Transform},
    wayland::{
        dmabuf::get_dmabuf,
        image_copy_capture::{BufferConstraints, CaptureFailureReason, CursorSession, CursorSessionRef, DmabufConstraints, Frame, FrameRef, Session, SessionRef},
        shm::{BufferData, with_buffer_contents, with_buffer_contents_mut},
    },
};

/// What a capture source shows: a screen, one window (by its id; the
/// source was made from its handle in the foreign-toplevel list), or one
/// of a screen's workspaces (by its number, as asked: Olo's own
/// protocol, `protocol`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Target {
    Output,
    Window(u64),
    Workspace(u32),
}

/// A screen can reuse its Output after unplug. Keep a separate lifetime
/// for capture sources, including ones that have no open session.
#[derive(Default)]
struct Attachment(std::cell::RefCell<std::rc::Rc<()>>);
struct SourceAttachment(std::rc::Weak<()>);

pub(crate) fn attach_source(source: &ImageCaptureSource, output: &Output) {
    let attached = output.user_data().get_or_insert(Attachment::default);
    source.user_data().insert_if_missing(|| SourceAttachment(std::rc::Rc::downgrade(&attached.0.borrow())));
}

pub(crate) fn still_attached(source: &ImageCaptureSource) -> bool {
    source.user_data().get::<SourceAttachment>().is_some_and(|origin| origin.0.upgrade().is_some())
}

/// In a window source's user data: which window.
pub struct WindowSource(pub u64);

/// In a workspace source's user data: which display's, and which of its
/// workspaces.
pub struct WorkspaceSource {
    pub output: WeakOutput,
    pub index: u32,
}

/// What a workspace's picture needs of the desktop, for one display's
/// frame (`AnvilState::capture_desk`).
#[derive(Default)]
pub struct Desk {
    /// The workspace it shows, and its last.
    pub showing: u32,
    pub last: u32,
    /// Every workspace is the one it shows (in Rescue: of nothing).
    pub rescue: bool,
    /// Each workspace's colour.
    pub colors: Vec<Color32F>,
    /// The windows parked on it, bottom first, each with the workspace
    /// it's on (not hidden ones).
    pub parked: Vec<(crate::shell::WindowElement, u32)>,
    /// Those on each of its workspaces (picture in picture), front
    /// first, where they are.
    pub everywhere: Vec<(crate::shell::WindowElement, smithay::utils::Point<i32, smithay::utils::Logical>)>,
}

impl Desk {
    /// Workspace `index` as asked (one past the last is the last).
    pub fn index(&self, index: u32) -> u32 {
        index.min(self.last)
    }

    /// Whether workspace `index` is the one the display shows: its
    /// picture is the display's.
    pub fn shows(&self, index: u32) -> bool {
        self.rescue || self.index(index) == self.showing
    }

    /// The windows on workspace `index` while it doesn't show, front
    /// first, each where it was left.
    pub fn windows(&self, index: u32) -> Vec<(crate::shell::WindowElement, smithay::utils::Point<i32, smithay::utils::Logical>)> {
        let index = self.index(index);
        let parked = self.parked.iter().rev().filter(|(_, ws)| *ws == index).map(|(w, _)| (w.clone(), w.meta().saved_location.get()));
        self.everywhere.iter().cloned().chain(parked).collect()
    }
}

/// Olo's own Wayland protocol (crates/capture/protocols): a workspace as
/// a capture source, and a source fitted to a size.
#[allow(non_upper_case_globals, non_camel_case_types, unused_imports, dead_code, missing_docs, clippy::all)]
pub mod protocol {
    use smithay::reexports::{
        wayland_protocols::ext::image_capture_source::v1::server::*,
        wayland_server::{self, protocol::*},
    };
    pub mod __interfaces {
        use smithay::reexports::{
            wayland_protocols::ext::image_capture_source::v1::server::__interfaces::*,
            wayland_server::{backend as wayland_backend, protocol::__interfaces::*},
        };
        wayland_scanner::generate_interfaces!("../capture/protocols/olo-image-capture-source-v1.xml");
    }
    use self::__interfaces::*;
    wayland_scanner::generate_server_code!("../capture/protocols/olo-image-capture-source-v1.xml");
}

use protocol::olo_image_capture_source_manager_v1::{self as olo_sources, OloImageCaptureSourceManagerV1};
use smithay::wayland::image_capture_source::ImageCaptureSource;

/// In a fitted source's user data: the source it draws, and the most it
/// may be (`fit_within`).
pub struct FittedSource {
    pub of: ImageCaptureSource,
    pub most: (u32, u32),
}

/// What a picture of `size` is drawn at in a source fitted to at most
/// `most`: as it is if it fits, else smaller, its shape kept, each side
/// even (what video encoders take).
pub fn fit_within(size: Size<i32, Physical>, most: (u32, u32)) -> Size<i32, Physical> {
    let (w, h) = (f64::from(size.w.max(1)), f64::from(size.h.max(1)));
    let k = (f64::from(most.0.max(2)) / w).min(f64::from(most.1.max(2)) / h);
    if k >= 1.0 {
        return size;
    }
    let even = |v: f64| ((v.round() as i32) & !1).max(2);
    (even(w * k), even(h * k)).into()
}

/// The global for Olo's own sources, offered to Olo's own programs only
/// (those on app_server's direct socket, as the other capture globals
/// are: wlproxy passes on only globals it knows).
pub struct OloSources;

impl OloSources {
    pub fn offer<D>(display: &smithay::reexports::wayland_server::DisplayHandle) -> smithay::reexports::wayland_server::backend::GlobalId
    where
        D: smithay::reexports::wayland_server::GlobalDispatch<OloImageCaptureSourceManagerV1, OloSources>
            + smithay::reexports::wayland_server::Dispatch<OloImageCaptureSourceManagerV1, OloSourcesBound>
            + 'static,
    {
        display.create_global::<D, OloImageCaptureSourceManagerV1, _>(1, OloSources)
    }
}

/// A client's binding of it.
pub struct OloSourcesBound;

impl<D> smithay::wayland::GlobalDispatch2<OloImageCaptureSourceManagerV1, D> for OloSources
where
    D: smithay::reexports::wayland_server::Dispatch<OloImageCaptureSourceManagerV1, OloSourcesBound> + 'static,
{
    fn bind(
        &self,
        _state: &mut D,
        _dh: &smithay::reexports::wayland_server::DisplayHandle,
        _client: &smithay::reexports::wayland_server::Client,
        resource: smithay::reexports::wayland_server::New<OloImageCaptureSourceManagerV1>,
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, D>,
    ) {
        data_init.init(resource, OloSourcesBound);
    }
}

impl<D> smithay::wayland::Dispatch2<OloImageCaptureSourceManagerV1, D> for OloSourcesBound
where
    D: smithay::wayland::image_capture_source::ImageCaptureSourceHandler,
{
    fn request(
        &self,
        _state: &mut D,
        _client: &smithay::reexports::wayland_server::Client,
        _resource: &OloImageCaptureSourceManagerV1,
        request: olo_sources::Request,
        _dh: &smithay::reexports::wayland_server::DisplayHandle,
        data_init: &mut smithay::reexports::wayland_server::DataInit<'_, D>,
    ) {
        use smithay::wayland::image_capture_source::ImageCaptureSourceData;
        let mut made = |source| {
            let made = ImageCaptureSource::new();
            let resource = data_init.init(source, ImageCaptureSourceData { source: made.clone() });
            made.add_instance(&resource);
            made
        };
        match request {
            olo_sources::Request::CreateWorkspaceSource { source, output, workspace } => {
                let made = made(source);
                // (A display gone already: a source of nothing, whose
                // sessions stop.)
                if let Some(output) = Output::from_resource(&output) {
                    attach_source(&made, &output);
                    made.user_data().insert_if_missing(|| WorkspaceSource { output: output.downgrade(), index: workspace });
                }
            }
            olo_sources::Request::CreateFittedSource { source, of, width, height } => {
                let made = made(source);
                if let Some(of) = ImageCaptureSource::from_resource(&of) {
                    made.user_data().insert_if_missing(|| FittedSource { of, most: (width, height) });
                }
            }
            olo_sources::Request::Destroy => {}
        }
    }
}

/// The windows mostly on `output`, whose frames are taken with its frame;
/// none while the screen is locked (a window's share pauses on its last
/// frame: nothing but the lock screen is shown then).
pub fn windows_on(space: &smithay::desktop::Space<crate::shell::WindowElement>, output: &Output, locked: bool) -> Vec<u64> {
    if locked {
        return Vec::new();
    }
    space.elements().filter(|w| space.outputs_for_element(w).first() == Some(output)).map(|w| w.id()).collect()
}

/// What a session shows this frame: the screen (its own elements, made by
/// `screen`: the overlays, overview, background and pointer), a window
/// alone (None: it went) or a workspace (the screen's picture while it
/// shows there, or locked; else its windows as they are, `desk`'s).
#[allow(clippy::too_many_arguments)]
pub fn picture<'a, R>(
    renderer: &mut R,
    output: &Output,
    space: &smithay::desktop::Space<crate::shell::WindowElement>,
    parked: &[crate::shell::WindowElement],
    desk: &Desk,
    what: Target,
    locked: bool,
    screen: impl FnOnce() -> (
        Vec<crate::render::CustomRenderElements<R>>,
        Option<&'a crate::overview::Overview>,
        Color32F,
        Option<(smithay::utils::Point<f64, smithay::utils::Logical>, &'a smithay::input::pointer::CursorImageStatus)>,
    ),
) -> Option<Picture<crate::render::FrameElements<R, crate::shell::WindowRenderElement<R>>>>
where
    R: Renderer + smithay::backend::renderer::ImportAll + smithay::backend::renderer::ImportMem,
    R::TextureId: Texture + Clone + Send + 'static,
{
    match what {
        Target::Workspace(index) if !locked && !desk.shows(index) => {
            let (elements, scale) = crate::render::workspace_picture(renderer, output, space, &desk.windows(index));
            let clear = desk.colors.get(desk.index(index) as usize).copied().unwrap_or(Color32F::BLACK);
            Some(Picture { elements, clear, size: size(output)?, scale })
        }
        Target::Output | Target::Workspace(_) => {
            // (A share of the workspace showing: that workspace, at rest,
            // while the display slides to the one beside under a swipe.)
            let _at_rest = matches!(what, Target::Workspace(_)).then(crate::swipe::at_rest);
            let (overlays, overview, color, pointer) = screen();
            let (elements, clear, scale) = crate::render::capture_elements(renderer, output, space, overlays, overview, color, locked, pointer, true);
            Some(Picture { elements, clear, size: size(output)?, scale })
        }
        Target::Window(id) => {
            let (mut elements, size, scale) = crate::render::window_picture(renderer, space, parked, output, id)?;
            // The pointer, over the window's content (a shown window's).
            let (_, _, _, pointer) = screen();
            if let Some((at, status)) = pointer
                && let Some(origin) = crate::render::content_origin(space, id)
            {
                let area = smithay::utils::Rectangle::new(origin.to_f64(), size.to_f64().to_logical(scale));
                let drawn = crate::render::captured_pointer(renderer, area, scale, at, status);
                elements.splice(0..0, drawn.into_iter().map(|e| crate::render::FrameElements::Normal(crate::render::OutputRenderElements::Custom(e))));
            }
            // A recording's caption, low on the window's picture.
            let caption = crate::showing::caption_elements(renderer, size, scale);
            elements.splice(0..0, caption.into_iter().map(|e| crate::render::FrameElements::Normal(crate::render::OutputRenderElements::Custom(crate::render::CustomRenderElements::Overlay(e)))));
            Some(Picture { elements, clear: Color32F::TRANSPARENT, size, scale })
        }
    }
}

/// What a session's source shows.
pub fn target(session: &SessionRef) -> Option<(Target, Option<Output>)> {
    target_of(&session.source())
}

/// The most a session's frames may be, if its source is a fitted one.
pub fn fitted(session: &SessionRef) -> Option<(u32, u32)> {
    session.source().user_data().get::<FittedSource>().map(|f| f.most)
}

/// What `source` shows (a fitted one: what the source it draws shows).
pub fn target_of(source: &ImageCaptureSource) -> Option<(Target, Option<Output>)> {
    if let Some(FittedSource { of, .. }) = source.user_data().get::<FittedSource>() {
        return target_of(of);
    }
    if let Some(WindowSource(id)) = source.user_data().get::<WindowSource>() {
        return Some((Target::Window(*id), None));
    }
    if let Some(WorkspaceSource { output, index }) = source.user_data().get::<WorkspaceSource>() {
        return Some((Target::Workspace(*index), Some(output.upgrade()?)));
    }
    let output = source.user_data().get::<WeakOutput>()?.upgrade()?;
    Some((Target::Output, Some(output)))
}

/// The display a workspace source's workspace is of.
pub fn workspace_output(source: &ImageCaptureSource) -> Option<Output> {
    source.user_data().get::<WorkspaceSource>()?.output.upgrade()
}

smithay::backend::renderer::element::render_elements! {
    /// A session's picture: as it is, or drawn smaller to fit (a fitted
    /// source's).
    pub Fitting<R, E> where R: ImportAll + ImportMem;
    Whole=smithay::backend::renderer::element::Wrap<E>,
    Smaller=crate::render::Placed<E>,
    Clipped=smithay::backend::renderer::element::utils::CropRenderElement<crate::render::Placed<E>>,
}

/// The identifier window `id` has in the foreign-toplevel list (how the
/// portal finds a window Olo's IPC named).
pub fn toplevel_identifier(id: u64) -> String {
    format!("olo-{id}")
}

pub fn window_of_identifier(identifier: &str) -> Option<u64> {
    identifier.strip_prefix("olo-")?.parse().ok()
}

/// What a session is drawn from this frame: its elements and background,
/// and the picture's size and scale.
pub struct Picture<E> {
    pub elements: Vec<E>,
    pub clear: Color32F,
    pub size: Size<i32, Physical>,
    pub scale: f64,
}

/// A client's capture session, and what it last saw.
struct Cast {
    session: Session,
    seen: Seen,
}

/// What a session last saw, and where its frames are drawn.
#[derive(Default)]
struct Seen {
    /// What changed since its last frame, at the size, scale and
    /// background it is of. None: it has had no frame, or the last one
    /// didn't reach it. The next comes at once, and whole.
    last: Option<(OutputDamageTracker, Size<i32, Physical>, f64, Color32F)>,
    targets: Targets,
}

impl Seen {
    /// Where `elements` over `clear` differ from its last frame. None:
    /// nowhere.
    fn changed<E: Element>(&mut self, elements: &[E], clear: Color32F, (size, scale): (Size<i32, Physical>, f64)) -> Result<Option<Vec<Rectangle<i32, BufferCoords>>>, OutputNoMode> {
        // (The tracker isn't told the background here. A new one reports
        // the whole picture.)
        if self.last.as_ref().is_none_or(|(_, s, sc, c)| (*s, *sc, *c) != (size, scale, clear)) {
            self.last = Some((OutputDamageTracker::new(size, scale, Transform::Normal), size, scale, clear));
        }
        let (damage, _) = self.last.as_mut().unwrap().0.damage_output(1, elements)?;
        Ok(damage.map(|d| d.iter().map(|r| Rectangle::new((r.loc.x, r.loc.y).into(), (r.size.w, r.size.h).into())).collect()))
    }
}

/// A lit mirror on another GPU can take over for a dark panel. A GL
/// texture name only identifies its storage in the original context.
struct ShmTarget {
    context: ErasedContextId,
    texture: GlesTexture,
    tracker: OutputDamageTracker,
    size: Size<i32, Physical>,
    scale: f64,
}

/// Where a session's frames are drawn.
#[derive(Default)]
struct Targets {
    /// Its shared-memory frames, drawn here first (only where they
    /// changed) and read back.
    target: Option<ShmTarget>,
    /// The shared-memory buffer that received the texture's last frame,
    /// until another session draws into it (`drawn_by_another`).
    /// Keep its identity alone so a discarded pool can go away.
    last_shm: Option<ObjectId>,
    /// The two buffers used before that one, the one unused longest
    /// first, and the bounds of what each has missed since its own last
    /// frame (`rotate`).
    older: Vec<(ObjectId, Rectangle<i32, BufferCoords>)>,
    /// The dmabuf it was last drawn into, which holds that frame unless the
    /// client damages it: drawn into again, only what changed is.
    drawn_into: Option<(smithay::reexports::wayland_server::protocol::wl_buffer::WlBuffer, OutputDamageTracker, Size<i32, Physical>, f64)>,
}

/// A client's cursor session on a screen: where the pointer is on it, and
/// its picture apart from the screen's (the portal's cursor sent as
/// metadata, for an app that draws it itself: a remote desktop's viewer).
struct CursorCast {
    session: CursorSession,
    seen: Seen,
}

fn cursor_on(session: &CursorSessionRef, output: &Output) -> bool {
    session.source().user_data().get::<WeakOutput>().and_then(|w| w.upgrade()).is_some_and(|o| o == *output)
}

/// A cursor's picture is a square this many points wide, whatever its
/// shape (Haiku's cursors are drawn on 32; a program's own larger than
/// that is cut).
pub const CURSOR_BOX: f64 = 32.0;

/// The size of the cursor's picture on a screen at `scale`, in pixels.
pub fn cursor_size(scale: f64) -> Size<i32, Physical> {
    let side = (CURSOR_BOX * scale).ceil() as i32;
    (side, side).into()
}

/// What a client's buffers for the cursor on `output` must be (shared
/// memory: it's small).
pub fn cursor_constraints(output: &Output) -> BufferConstraints {
    let (scale, fit) = cursor_fit(output);
    cursor_constraints_for(cursor_size(scale * fit.factor))
}

/// Use the same source pixels and letterbox as the frame.
fn cursor_fit(output: &Output) -> (f64, crate::render::Fit) {
    let Some(source) = crate::render::mirror_source(output) else {
        return (output.current_scale().fractional_scale(), crate::render::Fit { factor: 1.0, offset: (0, 0).into(), clip: None });
    };
    let scale = source.current_scale().fractional_scale();
    (scale, crate::render::fit(size(&source).unwrap_or_default(), size(output).unwrap_or_default()))
}

fn cursor_constraints_for(size: Size<i32, Physical>) -> BufferConstraints {
    BufferConstraints { size: (size.w, size.h).into(), shm: vec![wl_shm::Format::Argb8888], dma: None }
}

/// A frame drawn into a client's dmabuf, told once the GPU is done.
struct Drawn {
    session: SessionRef,
    frame: Frame,
    sync: SyncPoint,
    damage: Vec<Rectangle<i32, BufferCoords>>,
    presented: Duration,
}

#[derive(Default)]
pub struct Captures {
    casts: Vec<Cast>,
    /// Frames asked for, by session, waiting for their output's frame.
    pending: Vec<(SessionRef, Frame)>,
    cursors: Vec<CursorCast>,
    /// Cursor frames asked for, waiting for the cursor's picture to change
    /// (the first: for its output's next frame).
    pending_cursors: Vec<(CursorSessionRef, Frame)>,
    drawn: Vec<Drawn>,
    /// The DRM loop needs to update its fence watches, even if a new
    /// frame took a cancelled one's place in the same dispatch.
    pub(crate) drawn_changed: bool,
    /// Whether a session's last frame has come since its client destroyed
    /// it (`ended`).
    ended: bool,
    /// The dmabufs app_server draws into: the render node and the formats
    /// it renders (None: shared memory only).
    pub dma: Option<DmabufConstraints>,
}

impl std::fmt::Debug for Captures {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Captures").field("casts", &self.casts.len()).field("pending", &self.pending.len()).field("drawn", &self.drawn.len()).finish()
    }
}

/// The size a picture of `output` is, in pixels (its mode, turned as the
/// screen is).
pub fn size(output: &Output) -> Option<Size<i32, Physical>> {
    let mode = output.current_mode()?;
    Some(output.current_transform().transform_size(mode.size))
}

/// What a client's buffers for `output` must be.
pub fn constraints(output: &Output, dma: Option<DmabufConstraints>) -> Option<BufferConstraints> {
    size(output).map(|size| constraints_of(size, dma))
}

/// What a client's buffers for a picture of `size` must be.
pub fn constraints_of(size: Size<i32, Physical>, dma: Option<DmabufConstraints>) -> BufferConstraints {
    BufferConstraints { size: (size.w, size.h).into(), shm: vec![wl_shm::Format::Xrgb8888, wl_shm::Format::Argb8888], dma }
}

/// The formats app_server can draw captures into, from what its renderer
/// renders: BGRx and BGRA, with their modifiers.
pub fn dma_constraints(node: smithay::backend::drm::DrmNode, formats: &smithay::backend::allocator::format::FormatSet) -> Option<DmabufConstraints> {
    let formats: Vec<_> =
        [Fourcc::Xrgb8888, Fourcc::Argb8888].into_iter().map(|code| (code, formats.iter().filter(|f| f.code == code).map(|f| f.modifier).collect::<Vec<_>>())).filter(|(_, m)| !m.is_empty()).collect();
    (!formats.is_empty()).then_some(DmabufConstraints { node, formats })
}

impl Captures {
    /// A new session, kept until the client ends it (dropping it would
    /// stop it).
    pub fn add(&mut self, session: Session) {
        self.casts.push(Cast { session, seen: Seen::default() });
    }

    /// Whether any session waits for a frame (else there's nothing to
    /// look at each frame).
    pub fn pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Drop the sessions that have ended. Whether a share went.
    pub fn forget_ended(&mut self) -> bool {
        let before = self.casts.len();
        self.casts.retain(|c| !c.session.has_ended());
        self.cursors.retain(|c| !c.session.has_ended());
        self.ended = false;
        self.casts.len() != before
    }

    /// Whether a frame that came was the last of a session its client had
    /// destroyed. Only a frame's coming ends one without a word from the
    /// client.
    pub fn ended(&self) -> bool {
        self.ended
    }

    /// Frames have come or failed.
    fn frames_came(&mut self) {
        self.ended = self.casts.iter().any(|c| c.session.has_ended()) || self.cursors.iter().any(|c| c.session.has_ended());
    }

    /// A frame `session` asked for, drawn with its output's next frame
    /// (a window's: that of the output it is mostly on).
    pub fn queue(&mut self, session: &SessionRef, frame: Frame) {
        if target(session).is_none() {
            frame.fail(CaptureFailureReason::Unknown);
            return;
        }
        self.pending.push((session.clone(), frame));
    }

    /// The client destroyed `frame`. If it still waits, it is not drawn:
    /// its buffer may hold another session's picture by now, and the
    /// change it waited for is the next request's. So is the change of
    /// one drawn that the GPU hasn't finished: its buffer can't be relied
    /// on either, so the next is drawn whole, with a fence of its own.
    pub fn take_back(&mut self, frame: &FrameRef) {
        self.pending.retain(|(_, f)| *f != *frame);
        self.pending_cursors.retain(|(_, f)| *f != *frame);
        if let Some(i) = self.drawn.iter().position(|d| d.frame == *frame) {
            let session = self.drawn.swap_remove(i).session;
            self.drawn_changed = true;
            if let Some(cast) = self.casts.iter_mut().find(|c| c.session == session) {
                cast.seen = Seen::default();
            }
        }
    }

    /// A new cursor session, kept until the client ends it.
    pub fn add_cursor(&mut self, session: CursorSession) {
        self.cursors.push(CursorCast { session, seen: Seen::default() });
    }

    /// Whether any client follows the cursor (else nothing to tell).
    pub fn has_cursors(&self) -> bool {
        !self.cursors.is_empty()
    }

    /// A cursor frame `session` asked for: drawn when the cursor's
    /// picture next changes (the first at once, with its screen's frame).
    pub fn queue_cursor(&mut self, session: &CursorSessionRef, frame: Frame) {
        self.pending_cursors.push((session.clone(), frame));
    }

    /// Dropping the session tells the client it stopped and fails its
    /// active frame. Then we can release our copy of the frame.
    pub(crate) fn stop_cursors_on(&mut self, output: &Output) {
        self.cursors.retain(|c| !cursor_on(&c.session, output));
        self.pending_cursors.retain(|(s, _)| !cursor_on(s, output));
    }

    /// `output`'s frame: its cursor sessions told where the pointer is
    /// on it (`at`, in the desktop's points; None off it, or hidden) and
    /// its hotspot, and the cursor frames waiting drawn if its picture
    /// (`status`) changed since their session's last.
    pub fn cursors<R>(
        &mut self,
        renderer: &mut R,
        output: &Output,
        area: Rectangle<f64, smithay::utils::Logical>,
        presented: Duration,
        at: smithay::utils::Point<f64, smithay::utils::Logical>,
        status: &smithay::input::pointer::CursorImageStatus,
    ) where
        R: Renderer + Bind<Dmabuf> + Offscreen<GlesTexture> + ExportMem + ImportAll + ImportMem,
        R::Error: std::fmt::Debug,
        R::TextureId: Texture + Clone + Send + 'static,
    {
        let on = |s: &CursorSessionRef| cursor_on(s, output);
        if !self.cursors.iter().any(|c| on(&c.session)) {
            return;
        }
        let (scale, fit) = cursor_fit(output);
        let hidden = matches!(status, smithay::input::pointer::CursorImageStatus::Hidden);
        let named = crate::cursor::named(status).map(|icon| crate::cursor::buffer(icon, scale));
        let image = named.as_ref().map(|(_, image)| image.as_ref());
        let source_hotspot = crate::cursor::hotspot(status, scale, image);
        let hotspot = source_hotspot.upscale(fit.factor).to_i32_round::<i32>();
        let position = (!hidden && area.contains(at)).then(|| {
            let corner = crate::render::cursor_corner(at - area.loc, scale, source_hotspot);
            let p = corner.to_f64().upscale(fit.factor).to_i32_round::<i32>() + fit.offset + hotspot;
            smithay::utils::Point::<i32, BufferCoords>::from((p.x, p.y))
        });
        for c in &self.cursors {
            if on(&c.session) {
                c.session.set_cursor_hotspot((hotspot.x, hotspot.y));
                c.session.set_cursor_pos(position);
            }
        }
        if self.pending_cursors.is_empty() {
            return;
        }
        let mut size = cursor_size(scale * fit.factor);
        if let Some(image) = image {
            size.w = size.w.max((f64::from(image.size.0) * fit.factor).round() as i32);
            size.h = size.h.max((f64::from(image.size.1) * fit.factor).round() as i32);
        }
        let mut elements = None;
        for (session, frame) in std::mem::take(&mut self.pending_cursors) {
            if !on(&session) || hidden {
                self.pending_cursors.push((session, frame));
                continue;
            }
            if frame.has_failed() {
                continue;
            }
            let Some(cast) = self.cursors.iter_mut().find(|c| c.session.as_ref() == session) else {
                frame.fail(CaptureFailureReason::Stopped);
                continue;
            };
            if session.current_constraints().is_some_and(|c| c.size != (size.w, size.h).into()) {
                session.update_constraints(cursor_constraints_for(size));
                frame.fail(CaptureFailureReason::BufferConstraints);
                continue;
            }
            let elements = elements.get_or_insert_with(|| {
                crate::render::cursor_picture(renderer, scale, status, named.as_ref())
                    .into_iter()
                    .map(|e| smithay::backend::renderer::element::utils::RescaleRenderElement::from_element(e, (0, 0).into(), fit.factor))
                    .collect::<Vec<_>>()
            });
            let damage = match cast.seen.changed(elements, Color32F::TRANSPARENT, (size, scale)) {
                Ok(Some(damage)) => damage,
                Ok(None) => {
                    self.pending_cursors.push((session, frame));
                    continue;
                }
                Err(_) => {
                    frame.fail(CaptureFailureReason::Unknown);
                    continue;
                }
            };
            let buffer = frame.buffer().id();
            match draw(renderer, &mut cast.seen.targets, &frame, elements, Color32F::TRANSPARENT, (size, scale), &damage, None) {
                // (Shared memory alone, `cursor_constraints_for`: done.)
                Ok(_) => frame.success(Transform::Normal, damage, presented),
                Err(e) => {
                    tracing::warn!("cursor capture for {}: {e}", output.name());
                    cast.seen.last = None;
                    frame.fail(e.reason());
                }
            }
            let others = self.cursors.iter_mut().filter(|c| c.session != session).map(|c| &mut c.seen.targets);
            drawn_by_another(&buffer, others.chain(self.casts.iter_mut().map(|c| &mut c.seen.targets)));
        }
        self.frames_came();
    }

    /// Whether a frame of a workspace waits (only then is the desk
    /// gathered for it, `AnvilState::capture_desk`).
    pub fn workspace_pending(&self) -> bool {
        self.pending.iter().any(|(s, _)| matches!(target(s), Some((Target::Workspace(_), _))))
    }

    /// Whether any client keeps a session open.
    pub fn live(&self) -> bool {
        !self.casts.is_empty()
    }

    /// Shared workspaces on this display and directly shared windows on any display.
    fn followed_targets<'a>(&'a self, output: &'a Output, last: u32) -> impl Iterator<Item = Target> + 'a {
        self.casts.iter().filter_map(move |c| match target(&c.session.as_ref()) {
            Some((Target::Workspace(i), Some(o))) if o == *output || crate::render::mirror_source(&o).as_ref() == Some(output) => Some(Target::Workspace(i.min(last))),
            Some((Target::Window(id), _)) => Some(Target::Window(id)),
            _ => None,
        })
    }

    /// Check a single commit without collecting all the parked windows.
    pub(crate) fn follows(&self, output: &Output, last: u32, id: u64, workspace: Option<u32>) -> bool {
        self.followed_targets(output, last).any(|t| t == Target::Window(id) || Some(t) == workspace.map(Target::Workspace))
    }

    pub fn followed(&self, output: &Output, last: u32) -> (HashSet<u32>, HashSet<u64>) {
        let (mut workspaces, mut windows) = (HashSet::new(), HashSet::new());
        for target in self.followed_targets(output, last) {
            match target {
                Target::Workspace(i) => workspaces.insert(i),
                Target::Window(id) => windows.insert(id),
                Target::Output => continue,
            };
        }
        (workspaces, windows)
    }

    /// Stop the sessions of window `id` (it went).
    pub fn window_gone(&mut self, id: u64) {
        self.stop_shares(|s| matches!(target(s), Some((Target::Window(w), _)) if w == id));
    }

    /// An output or workspace share belongs to this display, including
    /// a fitted copy. A shared window can follow its move to another one.
    pub(crate) fn output_gone(&mut self, output: &Output) -> bool {
        if let Some(attached) = output.user_data().get::<Attachment>() {
            attached.0.replace(std::rc::Rc::new(()));
        }
        self.stop_shares(|s| matches!(target(s), Some((_, Some(o))) if o == *output))
    }

    fn stop_shares(&mut self, gone: impl Fn(&SessionRef) -> bool) -> bool {
        // Dropping the sessions fails their active frames as Stopped.
        // Release our frames and their fence watches even if the GPU
        // never signals after unplug.
        let before = self.casts.len();
        self.casts.retain(|c| !gone(&c.session));
        self.pending.retain(|(s, _)| !gone(s));
        let drawn = self.drawn.len();
        self.drawn.retain(|d| !gone(&d.session));
        self.drawn_changed |= drawn != self.drawn.len();
        before != self.casts.len()
    }

    /// Only frames submitted to the GPU have a fence to watch. A request
    /// waiting for damage can stay pending indefinitely.
    #[cfg(feature = "udev")]
    pub(crate) fn gpu_frames(&self) -> impl Iterator<Item = (&FrameRef, &SyncPoint)> {
        self.drawn.iter().map(|d| (&*d.frame, &d.sync))
    }

    fn wait_for_gpu(&mut self, frame: Drawn) {
        self.drawn.push(frame);
        self.drawn_changed = true;
    }

    /// Tell the frames whose drawing the GPU has finished.
    pub fn finish(&mut self) {
        let (done, rest): (Vec<_>, Vec<_>) = std::mem::take(&mut self.drawn).into_iter().partition(|d| d.sync.is_reached());
        self.drawn = rest;
        if done.is_empty() {
            return;
        }
        self.drawn_changed = true;
        for d in done {
            d.frame.success(Transform::Normal, d.damage, d.presented);
        }
        self.frames_came();
    }

    /// Whether a frame for `output`'s frame is waiting (so the caller can
    /// skip building what it draws): of it, or of a window `on_output`
    /// says is mostly on it.
    pub fn wanted(&self, output: &Output, on_output: impl Fn(u64) -> bool) -> bool {
        self.pending.iter().any(|(s, _)| match target(s) {
            Some((Target::Output | Target::Workspace(_), o)) => o.is_none_or(|o| o == *output),
            Some((Target::Window(id), _)) => on_output(id),
            None => true,
        })
    }

    /// Draw the frames waiting for `output`'s frame (of it, or of a window
    /// `on_output` says is mostly on it) whose picture changed since their
    /// session's last. `picture(renderer, target, cursor)` is what one
    /// shows (with the pointer if `cursor`); None: it's gone.
    pub fn take<R, E>(&mut self, renderer: &mut R, output: &Output, presented: Duration, on_output: impl Fn(u64) -> bool, picture: impl FnMut(&mut R, Target, bool) -> Option<Picture<E>>)
    where
        R: Renderer + Bind<Dmabuf> + Offscreen<GlesTexture> + ExportMem + ImportAll + ImportMem,
        R::Error: std::fmt::Debug,
        R::TextureId: Texture + 'static,
        E: RenderElement<R>,
    {
        self.take_with_display(renderer, output, presented, on_output, None, picture);
    }

    /// A headless display can lend its texture for the duration of a read.
    pub fn take_with_display<R, E>(
        &mut self,
        renderer: &mut R,
        output: &Output,
        presented: Duration,
        on_output: impl Fn(u64) -> bool,
        mut display: Option<(&OutputDamageTracker, &mut GlesTexture)>,
        mut picture: impl FnMut(&mut R, Target, bool) -> Option<Picture<E>>,
    ) where
        R: Renderer + Bind<Dmabuf> + Offscreen<GlesTexture> + ExportMem + ImportAll + ImportMem,
        R::Error: std::fmt::Debug,
        R::TextureId: Texture + 'static,
        E: RenderElement<R>,
    {
        self.finish();
        if !self.wanted(output, &on_output) {
            return;
        }
        // (By what's shown, with the pointer or not, and the most a
        // fitted source's frames may be.)
        type Key = (Target, bool, Option<(u32, u32)>);
        let mut built: HashMap<Key, Option<Picture<Fitting<R, E>>>> = HashMap::new();
        let mut gone = Vec::new();
        let pending = std::mem::take(&mut self.pending);
        for (session, frame) in pending {
            let mine = match target(&session) {
                None => {
                    frame.fail(CaptureFailureReason::Unknown);
                    continue;
                }
                Some((what @ (Target::Output | Target::Workspace(_)), o)) => match o {
                    None => {
                        frame.fail(CaptureFailureReason::Unknown);
                        continue;
                    }
                    Some(o) if o == *output => Some(what),
                    Some(_) => None,
                },
                Some((Target::Window(id), _)) => on_output(id).then_some(Target::Window(id)),
            };
            let Some(what) = mine else {
                self.pending.push((session, frame));
                continue;
            };
            if frame.has_failed() {
                continue;
            }
            let Some(cast) = self.casts.iter_mut().find(|c| c.session.as_ref() == session) else {
                frame.fail(CaptureFailureReason::Stopped);
                continue;
            };
            let (cursor, most) = (session.draw_cursor(), fitted(&session));
            let Some(pic) = built.entry((what, cursor, most)).or_insert_with(|| picture(renderer, what, cursor).map(|p| fit_picture(p, most))) else {
                if let Target::Window(id) = what {
                    gone.push(id);
                }
                frame.fail(CaptureFailureReason::Stopped);
                continue;
            };
            let (size, scale) = (pic.size, pic.scale);
            // The picture changed size (the screen's mode, the window): the
            // client must allocate again.
            if session.current_constraints().is_some_and(|c| c.size != (size.w, size.h).into()) {
                session.update_constraints(constraints_of(size, self.dma.clone()));
                frame.fail(CaptureFailureReason::BufferConstraints);
                continue;
            }
            // Only when something changed since its last frame.
            let damage = match cast.seen.changed(&pic.elements, pic.clear, (size, scale)) {
                Ok(Some(damage)) => damage,
                Ok(None) => {
                    self.pending.push((session, frame));
                    continue;
                }
                Err(_) => {
                    frame.fail(CaptureFailureReason::Unknown);
                    continue;
                }
            };
            let buffer = frame.buffer().id();
            // The share omits some layers (recording controls, for
            // example) and can add its own caption. The screen may also
            // be a commit behind. Compare the two actual pictures.
            let shown = match (&mut display, &cast.seen.last) {
                (Some((screen, texture)), Some((wanted, ..))) if what == Target::Output && !cursor && most.is_none() && screen.shows_picture(wanted, pic.clear) => Some(&mut **texture),
                _ => None,
            };
            match draw(renderer, &mut cast.seen.targets, &frame, &pic.elements, pic.clear, (size, scale), &damage, shown) {
                Ok(Some(sync)) => self.wait_for_gpu(Drawn { session: session.clone(), frame, sync, damage, presented }),
                Ok(None) => frame.success(Transform::Normal, damage, presented),
                Err(e) => {
                    tracing::warn!("capture for {}: {e}", output.name());
                    cast.seen.last = None;
                    frame.fail(e.reason());
                }
            }
            let others = self.casts.iter_mut().filter(|c| c.session != session).map(|c| &mut c.seen.targets);
            drawn_by_another(&buffer, others.chain(self.cursors.iter_mut().map(|c| &mut c.seen.targets)));
        }
        self.frames_came();
        for id in gone {
            self.window_gone(id);
        }
    }
}

/// `pic` as a session's frames are drawn: smaller to fit at most `most`
/// (a fitted source's), drawn so by the GPU as the frame is, its shape
/// kept and centred; else as it is.
fn fit_picture<R, E>(pic: Picture<E>, most: Option<(u32, u32)>) -> Picture<Fitting<R, E>>
where
    R: Renderer + ImportAll + ImportMem,
    R::TextureId: Texture + 'static,
    E: RenderElement<R>,
{
    use smithay::backend::renderer::element::{Wrap, utils::CropRenderElement};
    let Picture { elements, clear, size: whole, scale } = pic;
    let size = most.map_or(whole, |m| fit_within(whole, m));
    if size == whole {
        return Picture { elements: elements.into_iter().map(|e| Fitting::Whole(Wrap::from(e))).collect(), clear, size, scale };
    }
    let k = (f64::from(size.w) / f64::from(whole.w)).min(f64::from(size.h) / f64::from(whole.h));
    // Rounding the buffer to even sides can leave a margin.
    let drawn = whole.to_f64().upscale(k).to_i32_round::<i32>();
    let rect = Rectangle::new(((size.w - drawn.w) / 2, (size.h - drawn.h) / 2).into(), drawn);
    let placed = elements.into_iter().map(|e| crate::render::place(e, k, rect.loc));
    let elements = if drawn == size { placed.map(Fitting::Smaller).collect() } else { placed.filter_map(|e| CropRenderElement::from_element(e, scale, rect).map(Fitting::Clipped)).collect() };
    Picture { elements, clear, size, scale }
}

enum DrawError {
    Constraints,
    Other(String),
}

impl DrawError {
    fn reason(&self) -> CaptureFailureReason {
        match self {
            DrawError::Constraints => CaptureFailureReason::BufferConstraints,
            DrawError::Other(_) => CaptureFailureReason::Unknown,
        }
    }
}

impl std::fmt::Display for DrawError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            DrawError::Constraints => f.write_str("the buffer isn't one we can draw into"),
            DrawError::Other(e) => f.write_str(e),
        }
    }
}

/// Draw `elements` into `frame`'s buffer: a dmabuf on the GPU (the sync
/// point says when it is done), shared memory through the display's
/// matching texture or the session's own (done on return).
#[allow(clippy::too_many_arguments)]
fn draw<R, E>(
    renderer: &mut R,
    cast: &mut Targets,
    frame: &Frame,
    elements: &[E],
    clear: Color32F,
    (size, scale): (Size<i32, Physical>, f64),
    damage: &[Rectangle<i32, BufferCoords>],
    shown: Option<&mut GlesTexture>,
) -> Result<Option<SyncPoint>, DrawError>
where
    R: Renderer + Bind<Dmabuf> + Offscreen<GlesTexture> + ExportMem,
    R::Error: std::fmt::Debug,
    R::TextureId: Texture + 'static,
    E: RenderElement<R>,
{
    let other = |e: &dyn std::fmt::Debug| DrawError::Other(format!("{e:?}"));
    let buffer = frame.buffer();
    // A failed read or a frame sent elsewhere means the next shared-
    // memory buffer needs a full copy. Remember it only on success.
    let previous = cast.last_shm.take();
    if let Ok(dmabuf) = get_dmabuf(&buffer) {
        let mut dmabuf = dmabuf.clone();
        if dmabuf.width() != size.w as u32 || dmabuf.height() != size.h as u32 {
            return Err(DrawError::Constraints);
        }
        // The buffer it was last drawn into, untouched since: only what
        // changed is drawn. Another (buffers taking turns): all of it.
        let same = cast.drawn_into.as_ref().is_some_and(|(b, _, s, sc)| *b == buffer && *s == size && *sc == scale) && frame.damage().is_empty();
        if !same {
            cast.drawn_into = Some((buffer.clone(), OutputDamageTracker::new(size, scale, Transform::Normal), size, scale));
        }
        let tracker = &mut cast.drawn_into.as_mut().unwrap().1;
        let mut fb = renderer.bind(&mut dmabuf).map_err(|e| other(&e))?;
        let result = tracker.render_output(renderer, &mut fb, if same { 1 } else { 0 }, elements, clear).map_err(|e| other(&e))?;
        return Ok(Some(result.sync));
    }
    let data = with_buffer_contents(&buffer, |_, _, data: BufferData| data).map_err(|_| DrawError::Constraints)?;
    if data.width != size.w || data.height != size.h || !matches!(data.format, wl_shm::Format::Argb8888 | wl_shm::Format::Xrgb8888) {
        return Err(DrawError::Constraints);
    }
    // Keep the session's own tracker with its own texture. If it is
    // needed again it must catch up on every frame it skipped.
    let (texture, tracker, new_target) = if let Some(texture) = shown {
        (texture, None, false)
    } else {
        let context = renderer.context_id().erased();
        let new_target = cast.target.as_ref().is_none_or(|t| t.context != context || t.size != size || t.scale != scale);
        if new_target {
            let texture = renderer.create_buffer(Fourcc::Abgr8888, (size.w, size.h).into()).map_err(|e| other(&e))?;
            cast.target = Some(ShmTarget { context, texture, tracker: OutputDamageTracker::new(size, scale, Transform::Normal), size, scale });
        }
        let ShmTarget { texture, tracker, .. } = cast.target.as_mut().unwrap();
        (texture, Some(tracker), new_target)
    };
    let full = Rectangle::from_size((size.w, size.h).into());
    let (mapping, swizzle, region) = {
        let binding = renderer.bind(texture);
        let mut fb = match binding {
            Ok(fb) => fb,
            Err(ref e) => {
                let error = other(e);
                drop(binding);
                cast.target = None;
                return Err(error);
            }
        };
        let drawn = match tracker {
            Some(tracker) => tracker.render_output(renderer, &mut fb, 1, elements, clear).map_err(|e| other(&e))?.damage,
            None => None,
        };
        let changed = read_region(full, drawn.map_or(&[], Vec::as_slice), damage, Vec::new());
        let missed = rotate(&mut cast.older, previous.filter(|_| !new_target), &buffer.id(), changed);
        // Only this buffer needs the viewer's repairs.
        let region = missed.map_or(full, |area| read_region(full, &[], &[area], frame.damage()));
        // The software renderer can put the BGRA rows straight into
        // a fixed-size pool. On any failure overwrite the same region.
        if renderer.copy_framebuffer_to_shm(&fb, region, &buffer) {
            cast.last_shm = Some(buffer.id());
            return Ok(None);
        }
        // BGRA as it is in memory, where the GPU can give it (no swizzle).
        let mut read = |area| match renderer.copy_framebuffer(&fb, area, Fourcc::Argb8888) {
            Ok(m) => Ok((m, false)),
            Err(_) => renderer.copy_framebuffer(&fb, area, Fourcc::Abgr8888).map(|m| (m, true)).map_err(|e| other(&e)),
        };
        // GLES maps these textures from the top left. If a smaller
        // read fails or its rows are bottom up, keep the full read.
        if region != full
            && let Ok((mapping, swizzle)) = read(region)
            && mapping.flipped()
        {
            (mapping, swizzle, region)
        } else {
            let (mapping, swizzle) = read(full)?;
            (mapping, swizzle, full)
        }
    };
    let flipped = mapping.flipped();
    let pixels = renderer.map_texture(&mapping).map_err(|e| other(&e))?;
    let done = with_buffer_contents_mut(&buffer, |ptr, len, data| {
        // SAFETY: the pool is writable for this callback, separate from the GPU mapping.
        unsafe { write_rows(ptr, len, data, region, pixels, flipped, swizzle) }
    });
    match done {
        Ok(true) => {
            cast.last_shm = Some(buffer.id());
            Ok(None)
        }
        _ => Err(DrawError::Constraints),
    }
}

/// Add this update to the damage waiting for each other buffer, and
/// give the bounds of what `next` has missed (None: copy all of it). The
/// caller records the new front buffer only on success. A failed copy,
/// a different renderer or a new target starts the next frame afresh.
fn rotate(older: &mut Vec<(ObjectId, Rectangle<i32, BufferCoords>)>, previous: Option<ObjectId>, next: &ObjectId, changed: Rectangle<i32, BufferCoords>) -> Option<Rectangle<i32, BufferCoords>> {
    let Some(previous) = previous else {
        older.clear();
        return None;
    };
    for (_, missed) in older.iter_mut() {
        *missed = missed.merge(changed);
    }
    if previous == *next {
        return Some(changed);
    }
    let repair = older.iter().position(|(id, _)| id == next).map(|i| older.remove(i).1);
    if older.len() == 2 {
        older.remove(0);
    }
    older.push((previous, changed));
    repair
}

/// `buffer` no longer holds the last frame of any of `others`: the next
/// one they draw into it is drawn or copied whole, or it would leave the
/// picture of another window around their own change.
fn drawn_by_another<'a>(buffer: &ObjectId, others: impl Iterator<Item = &'a mut Targets>) {
    for targets in others {
        targets.last_shm.take_if(|last| last == buffer);
        targets.older.retain(|(id, _)| id != buffer);
        targets.drawn_into.take_if(|(last, ..)| last.id() == *buffer);
    }
}

/// One read covers the redraw, the damage reported to the client and
/// its damage_buffer requests. The texture has a normal transform.
/// Clip each request before merging so even large ones fit.
fn read_region(
    full: Rectangle<i32, BufferCoords>,
    drawn: &[Rectangle<i32, Physical>],
    changed: &[Rectangle<i32, BufferCoords>],
    damaged: Vec<Rectangle<i32, BufferCoords>>,
) -> Rectangle<i32, BufferCoords> {
    let rendered = drawn.iter().map(|r| Rectangle::new((r.loc.x, r.loc.y).into(), (r.size.w, r.size.h).into()));
    rendered.chain(changed.iter().copied()).chain(damaged).filter_map(|r| full.intersection(r)).reduce(Rectangle::merge).unwrap_or(full)
}

/// Copy the tightly packed read-back into its place in a padded buffer.
///
/// # Safety
/// `ptr` must point to a writable pool of `len` bytes disjoint from `pixels`.
unsafe fn write_rows(ptr: *mut u8, len: usize, data: BufferData, region: Rectangle<i32, BufferCoords>, pixels: &[u8], flipped: bool, swizzle: bool) -> bool {
    let (stride, start) = (data.stride as usize, data.offset as usize);
    let full = Rectangle::from_size((data.width, data.height).into());
    if region.size.w <= 0 || region.size.h <= 0 || full.intersection(region) != Some(region) {
        return false;
    }
    if data.stride <= 0 || data.width as usize > stride / 4 || start > len || data.height as usize > (len - start) / stride {
        return false;
    }
    let (row_bytes, rows) = (region.size.w as usize * 4, region.size.h as usize);
    if pixels.len() / row_bytes < rows {
        return false;
    }
    let first = start + region.loc.y as usize * stride + region.loc.x as usize * 4;
    for y in 0..rows {
        let from = if flipped { y } else { rows - 1 - y };
        let row = &pixels[from * row_bytes..(from + 1) * row_bytes];
        // SAFETY: the rectangle fits the buffer and the buffer fits the
        // pool, checked above. The client shares it, so take no references.
        unsafe {
            let line = ptr.add(first + y * stride);
            if swizzle {
                for (x, p) in row.as_chunks::<4>().0.iter().enumerate() {
                    line.add(x * 4).cast::<[u8; 4]>().write([p[2], p[1], p[0], p[3]]);
                }
            } else {
                line.copy_from_nonoverlapping(row.as_ptr(), row_bytes);
            }
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use smithay::backend::allocator::{Format, Fourcc, Modifier, format::FormatSet};

    #[test]
    fn one_read_covers_the_redraw_and_damage_from_both_sides() {
        use super::{Rectangle, read_region};
        let full = Rectangle::from_size((2560, 1440).into());
        let drawn = Rectangle::new((40, 20).into(), (32, 16).into());
        let changed = Rectangle::new((50, 25).into(), (30, 30).into());
        let repair = Rectangle::new((10, 15).into(), (4, 9).into());
        assert_eq!(read_region(full, &[drawn], &[changed], vec![repair]), Rectangle::new((10, 15).into(), (70, 40).into()));
        let past = Rectangle::new((2555, 1438).into(), (i32::MAX, i32::MAX).into());
        assert_eq!(read_region(full, &[], &[changed], vec![past]), Rectangle::new((50, 25).into(), (2510, 1415).into()));
        assert_eq!(read_region(full, &[drawn], &[changed], vec![full]), full);
    }

    #[test]
    fn a_partial_copy_leaves_neighbouring_pixels_and_padding_alone() {
        use super::{BufferData, Rectangle, wl_shm, write_rows};
        let data = BufferData { offset: 4, width: 3, height: 4, stride: 16, format: wl_shm::Format::Argb8888 };
        let region = Rectangle::new((1, 1).into(), (1, 2).into());
        let mut pool = [0xaa; 68];
        let mut expected = pool;
        let pixels = [1, 2, 3, 4, 5, 6, 7, 8];
        // SAFETY: the slices are disjoint and dst.len() covers the writable pool.
        let copy = |dst: &mut [u8], src: &[u8], flipped, swizzle| unsafe { write_rows(dst.as_mut_ptr(), dst.len(), data, region, src, flipped, swizzle) };
        assert!(copy(&mut pool, &pixels, true, false));
        expected[24..28].copy_from_slice(&pixels[..4]);
        expected[40..44].copy_from_slice(&pixels[4..]);
        assert_eq!(pool, expected);
        assert!(copy(&mut pool, &pixels, false, true));
        expected[24..28].copy_from_slice(&[7, 6, 5, 8]);
        expected[40..44].copy_from_slice(&[3, 2, 1, 4]);
        assert_eq!(pool, expected);
        assert!(!copy(&mut pool[..67], &pixels, true, false));
        assert!(!copy(&mut pool, &pixels[..7], true, false));
        assert_eq!(pool, expected);
    }

    #[test]
    fn dmabufs_of_bgrx_and_bgra_only() {
        let formats = FormatSet::from_iter([
            Format { code: Fourcc::Xrgb8888, modifier: Modifier::Linear },
            Format { code: Fourcc::Xrgb8888, modifier: Modifier::from(0x0300_0000_0000_0001) },
            Format { code: Fourcc::Abgr8888, modifier: Modifier::Linear },
        ]);
        let node = match smithay::backend::drm::DrmNode::from_dev_id(libc::makedev(226, 128)) {
            Ok(n) => n,
            // (No such device here: nothing to check against.)
            Err(_) => return,
        };
        let c = super::dma_constraints(node, &formats).unwrap();
        assert_eq!(c.formats.len(), 1);
        assert_eq!(c.formats[0].0, Fourcc::Xrgb8888);
        assert_eq!(c.formats[0].1.len(), 2);
        assert!(super::dma_constraints(node, &FormatSet::from_iter([Format { code: Fourcc::Abgr8888, modifier: Modifier::Linear }])).is_none());
    }

    #[test]
    fn fitted_smaller_never_larger() {
        use super::fit_within;
        let size = |w, h| smithay::utils::Size::<i32, smithay::utils::Physical>::from((w, h));
        // A 2× laptop display on a 1080p television: its shape kept.
        assert_eq!(fit_within(size(1920, 1200), (1920, 1080)), size(1728, 1080));
        // 5K made 4K's height, even each way.
        assert_eq!(fit_within(size(5120, 2880), (1920, 1080)), size(1920, 1080));
        assert_eq!(fit_within(size(1001, 999), (500, 500)), size(500, 498));
        // What fits is left as it is (an odd window too).
        assert_eq!(fit_within(size(801, 501), (1920, 1080)), size(801, 501));
    }

    #[test]
    fn a_workspace_shown_is_the_displays_picture() {
        let desk = super::Desk { showing: 1, last: 2, ..Default::default() };
        assert!(desk.shows(1) && !desk.shows(0) && !desk.shows(2));
        // (One past the last is the last; so is one further.)
        assert_eq!((desk.index(3), desk.index(9)), (2, 2));
        let shows_last = super::Desk { showing: 2, last: 2, ..Default::default() };
        assert!(shows_last.shows(3));
        // In Rescue every display shows its workspace of nothing.
        let rescue = super::Desk { rescue: true, ..desk };
        assert!(rescue.shows(0) && rescue.shows(2));
        assert!(super::Desk::default().windows(0).is_empty());
    }

    /// A client that asks for a frame and records when it arrives.
    #[cfg(feature = "udev")]
    mod viewer {
        use wayland_client::{
            Connection, Dispatch, QueueHandle, delegate_noop,
            protocol::{wl_buffer::WlBuffer, wl_callback, wl_output::WlOutput, wl_registry, wl_shm::WlShm, wl_shm_pool::WlShmPool},
        };
        use wayland_protocols::ext::{
            image_capture_source::v1::client::{
                ext_image_capture_source_v1::ExtImageCaptureSourceV1 as Source, ext_output_image_capture_source_manager_v1::ExtOutputImageCaptureSourceManagerV1 as Sources,
            },
            image_copy_capture::v1::client::{
                ext_image_copy_capture_frame_v1::{Event, ExtImageCopyCaptureFrameV1 as Frame},
                ext_image_copy_capture_manager_v1::ExtImageCopyCaptureManagerV1 as Copier,
                ext_image_copy_capture_session_v1::{Event as SessionEvent, ExtImageCopyCaptureSessionV1 as Session},
            },
        };

        #[derive(Default)]
        pub struct Viewer {
            pub outputs: Vec<WlOutput>,
            pub shm: Option<WlShm>,
            pub sources: Option<Sources>,
            pub copier: Option<Copier>,
            pub synced: usize,
            pub ready: usize,
            pub failed: usize,
            pub stopped: usize,
        }

        impl Dispatch<wl_registry::WlRegistry, ()> for Viewer {
            fn event(v: &mut Self, registry: &wl_registry::WlRegistry, event: wl_registry::Event, _: &(), _: &Connection, qh: &QueueHandle<Self>) {
                let wl_registry::Event::Global { name, interface, .. } = event else { return };
                match interface.as_str() {
                    "wl_output" => v.outputs.push(registry.bind(name, 1, qh, ())),
                    "wl_shm" => v.shm = Some(registry.bind(name, 1, qh, ())),
                    "ext_output_image_capture_source_manager_v1" => v.sources = Some(registry.bind(name, 1, qh, ())),
                    "ext_image_copy_capture_manager_v1" => v.copier = Some(registry.bind(name, 1, qh, ())),
                    _ => {}
                }
            }
        }
        impl Dispatch<wl_callback::WlCallback, ()> for Viewer {
            fn event(v: &mut Self, _: &wl_callback::WlCallback, _: wl_callback::Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                v.synced += 1;
            }
        }
        delegate_noop!(Viewer: ignore WlOutput);
        delegate_noop!(Viewer: ignore WlShm);
        delegate_noop!(Viewer: ignore WlShmPool);
        delegate_noop!(Viewer: ignore WlBuffer);
        delegate_noop!(Viewer: ignore Sources);
        delegate_noop!(Viewer: ignore Source);
        delegate_noop!(Viewer: ignore Copier);
        impl Dispatch<Session, ()> for Viewer {
            fn event(v: &mut Self, _: &Session, event: SessionEvent, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                if matches!(event, SessionEvent::Stopped) {
                    v.stopped += 1;
                }
            }
        }
        impl Dispatch<Frame, ()> for Viewer {
            fn event(v: &mut Self, _: &Frame, event: Event, _: &(), _: &Connection, _: &QueueHandle<Self>) {
                match event {
                    Event::Ready => v.ready += 1,
                    Event::Failed { .. } => v.failed += 1,
                    _ => {}
                }
            }
        }
    }

    /// A client may destroy a frame that the GPU still draws. The buffer
    /// must be drawn whole for its next request: with nothing new to draw
    /// in it there would be no fence, and the frame would be told ready
    /// while the GPU is still at the first. (No GPU here: the frame is
    /// put where `take` leaves one drawn into a dmabuf.)
    #[cfg(feature = "udev")]
    #[test]
    fn a_frame_taken_back_from_the_gpu_is_drawn_whole() {
        test_frame("capture::tests::a_frame_taken_back_from_the_gpu_is_drawn_whole", FrameTest::Dmabuf { export: true, cancel: true });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_resting_display_delivers_the_last_frame_on_its_fence() {
        test_frame("capture::tests::a_resting_display_delivers_the_last_frame_on_its_fence", FrameTest::Dmabuf { export: true, cancel: false });
    }

    #[cfg(feature = "udev")]
    #[test]
    fn a_resting_display_rechecks_only_a_draw_without_a_fence_fd() {
        test_frame("capture::tests::a_resting_display_rechecks_only_a_draw_without_a_fence_fd", FrameTest::Dmabuf { export: false, cancel: false });
    }

    #[cfg(feature = "udev")]
    #[test]
    #[ignore = "live: a shared memory frame moves between two software EGL contexts"]
    fn a_share_moving_to_another_renderer_copies_the_whole_frame() {
        test_frame("capture::tests::a_share_moving_to_another_renderer_copies_the_whole_frame", FrameTest::SwitchRenderer);
    }

    #[cfg(feature = "udev")]
    #[test]
    fn another_share_writing_the_same_buffer_forces_a_full_gpu_draw() {
        test_frame("capture::tests::another_share_writing_the_same_buffer_forces_a_full_gpu_draw", FrameTest::Reuse);
    }

    #[cfg(feature = "udev")]
    #[test]
    fn removing_a_display_stops_only_its_shares_even_while_the_gpu_is_busy() {
        test_frame("capture::tests::removing_a_display_stops_only_its_shares_even_while_the_gpu_is_busy", FrameTest::Unplug);
    }

    #[cfg(feature = "udev")]
    enum FrameTest {
        Unplug,
        Dmabuf { export: bool, cancel: bool },
        SwitchRenderer,
        Reuse,
    }

    /// A capture worker can open a display as the previous renderer
    /// releases its last handle. No window or physical GPU is needed.
    #[cfg(feature = "udev")]
    #[test]
    #[ignore = "live: reopen a shared software EGL display while a handle is retiring"]
    fn reopening_an_egl_display_survives_the_last_handles_release() {
        use smithay::backend::egl::{EGLContext, EGLDevice, EGLDisplay};
        use std::sync::Arc;

        let software = [("LIBGL_ALWAYS_SOFTWARE", "1"), ("GALLIUM_DRIVER", "llvmpipe"), ("LP_NUM_THREADS", "2"), ("MESA_SHADER_CACHE_DISABLE", "true")];
        crate::test_panels::isolated_with_env("capture::tests::reopening_an_egl_display_survives_the_last_handles_release", &software, || {
            let device = EGLDevice::enumerate().unwrap().find(EGLDevice::is_software).unwrap();
            // SAFETY: Smithay owns both displays on this software device.
            let open = || unsafe { EGLDisplay::new(device.clone()) }.unwrap();
            // Separate the final reference going away from the destructor
            // running, without depending on how two threads are scheduled.
            let handle = open().get_display_handle();
            let previous = Arc::try_unwrap(handle).unwrap();
            let current = open();
            assert_eq!(previous.handle, current.get_display_handle().handle);
            drop(previous);

            let context = EGLContext::new(&current).unwrap();
            // SAFETY: this thread owns the context and it has no surfaces.
            unsafe { context.make_current() }.unwrap();
            assert!(context.is_current());
            context.unbind().unwrap();
        });
    }

    #[cfg(feature = "udev")]
    fn switch_renderer(frame: &super::Frame, file: &std::fs::File) {
        use crate::test_panels::{HEIGHT, WIDTH};
        use smithay::backend::{
            egl::{EGLContext, EGLDevice, EGLDisplay},
            renderer::{Color32F, Offscreen, Renderer, element::solid::SolidColorRenderElement, gles::GlesRenderer},
        };
        use std::os::unix::fs::FileExt;

        let device = EGLDevice::enumerate().unwrap().find(EGLDevice::is_software).unwrap();
        // SAFETY: the display owns the device. Each renderer has its own context.
        let display = unsafe { EGLDisplay::new(device) }.unwrap();
        let renderer = || unsafe { GlesRenderer::new(EGLContext::new(&display).unwrap()) }.unwrap();
        let (mut a, mut b) = (renderer(), renderer());
        assert_ne!(a.context_id(), b.context_id());
        let mut targets = super::Targets::default();
        let draw = |renderer: &mut GlesRenderer, targets: &mut super::Targets| {
            let damage = [super::Rectangle::from_size((1, 1).into())];
            super::draw::<_, SolidColorRenderElement>(renderer, targets, frame, &[], Color32F::BLACK, ((WIDTH, HEIGHT).into(), 1.0), &damage, None).unwrap_or_else(|e| panic!("{e}"));
        };
        draw(&mut a, &mut targets);
        let mut old = targets.target.as_ref().unwrap().texture.clone();
        draw(&mut a, &mut targets);
        assert!(!old.is_unique_reference(), "the first renderer lost its cached texture");
        // The same GL name can refer to unrelated storage in the second context.
        let other: super::GlesTexture = b.create_buffer(super::Fourcc::Abgr8888, (WIDTH, HEIGHT).into()).unwrap();
        let last = (WIDTH * HEIGHT * 4 - 4) as u64;
        file.write_all_at(&[255; 4], last).unwrap();
        draw(&mut b, &mut targets);
        assert!(old.is_unique_reference(), "the second renderer reused the first renderer's texture");
        assert_ne!(targets.target.as_ref().unwrap().texture.tex_id(), other.tex_id());
        let mut pixel = [0; 4];
        file.read_exact_at(&mut pixel, last).unwrap();
        assert_eq!(pixel, [0, 0, 0, 255], "the copy stopped at the one damaged pixel");
    }

    #[cfg(feature = "udev")]
    fn test_frame(case: &str, test: FrameTest) {
        use super::{Drawn, OutputDamageTracker, SyncPoint, Transform};
        use crate::test_panels::{HEIGHT, Rig, WIDTH, isolated_with_env, ready};
        use smithay::backend::renderer::sync::{Fence, Interrupted};
        use std::io::Write;
        use std::os::{
            fd::{AsFd, AsRawFd, OwnedFd},
            unix::net::UnixStream,
        };
        use std::time::Duration;
        use wayland_client::{Connection, protocol::wl_shm::Format};
        use wayland_protocols::ext::image_copy_capture::v1::client::ext_image_copy_capture_manager_v1::Options;

        #[derive(Debug)]
        struct TestFence(UnixStream, bool);
        impl Fence for TestFence {
            fn is_signaled(&self) -> bool {
                ready(self.0.as_raw_fd(), 0)
            }
            fn wait(&self) -> Result<(), Interrupted> {
                panic!("a capture must not block the event loop")
            }
            fn is_exportable(&self) -> bool {
                self.1
            }
            fn export(&self) -> Option<OwnedFd> {
                self.1.then(|| self.0.try_clone().unwrap().into())
            }
        }

        let software = [("LIBGL_ALWAYS_SOFTWARE", "1"), ("GALLIUM_DRIVER", "llvmpipe"), ("LP_NUM_THREADS", "2"), ("MESA_SHADER_CACHE_DISABLE", "true")];
        isolated_with_env(case, &software, || {
            let mut rig = Rig::start();
            let (server, peer) = UnixStream::pair().unwrap();
            rig.state.display_handle.insert_client(server, std::sync::Arc::new(crate::state::ClientState::default())).unwrap();
            let conn = Connection::from_socket(peer).unwrap();
            let mut queue = conn.new_event_queue();
            let qh = queue.handle();
            let mut viewer = viewer::Viewer::default();
            let mut sync = |rig: &mut Rig, viewer: &mut viewer::Viewer| {
                let before = viewer.synced;
                conn.display().sync(&qh, ());
                rig.until("no Wayland round trip", |_| {
                    queue.flush().unwrap();
                    if let Some(guard) = queue.prepare_read()
                        && ready(guard.connection_fd().as_raw_fd(), 0)
                    {
                        guard.read().unwrap();
                    }
                    queue.dispatch_pending(viewer).unwrap();
                    viewer.synced > before
                });
            };
            conn.display().get_registry(&qh, ());
            sync(&mut rig, &mut viewer);

            let source = viewer.sources.as_ref().unwrap().create_source(viewer.outputs.last().unwrap(), &qh, ());
            let share = viewer.copier.as_ref().unwrap().create_session(&source, Options::empty(), &qh, ());
            let file = tempfile::tempfile().unwrap();
            file.set_len((WIDTH * HEIGHT * 4) as u64).unwrap();
            let pool = viewer.shm.as_ref().unwrap().create_pool(file.as_fd(), WIDTH * HEIGHT * 4, &qh, ());
            let buffer = pool.create_buffer(0, WIDTH, HEIGHT, WIDTH * 4, Format::Xrgb8888, &qh, ());
            let asked = share.create_frame(&qh, ());
            asked.attach_buffer(&buffer);
            asked.capture();
            sync(&mut rig, &mut viewer);

            if matches!(test, FrameTest::Unplug) {
                // One consumer waits for the GPU, a second for new content.
                // A third is watching the other display.
                let (session, frame) = rig.state.captures.pending.pop().unwrap();
                let gone = super::target(&session).unwrap().1.unwrap();
                let (fd, signal) = UnixStream::pair().unwrap();
                rig.state.captures.wait_for_gpu(Drawn { session, frame, sync: SyncPoint::from(TestFence(fd, true)), damage: Vec::new(), presented: Duration::ZERO });
                let mut fences = crate::udev::CaptureFences::default();
                fences.after_dispatch(&mut rig.state);
                let other = viewer.sources.as_ref().unwrap().create_source(&viewer.outputs[0], &qh, ());
                let copier = viewer.copier.clone().unwrap();
                for source in [&source, &other] {
                    let session = copier.create_session(source, Options::empty(), &qh, ());
                    let file = tempfile::tempfile().unwrap();
                    file.set_len((WIDTH * HEIGHT * 4) as u64).unwrap();
                    let pool = viewer.shm.as_ref().unwrap().create_pool(file.as_fd(), WIDTH * HEIGHT * 4, &qh, ());
                    let frame = session.create_frame(&qh, ());
                    frame.attach_buffer(&pool.create_buffer(0, WIDTH, HEIGHT, WIDTH * 4, Format::Xrgb8888, &qh, ()));
                    frame.capture();
                }
                sync(&mut rig, &mut viewer);
                assert_eq!((viewer.failed, viewer.stopped, viewer.ready), (0, 0, 0));
                rig.detach(&gone.name());
                // A hotplug can reuse the connector before clients or
                // the fence watch see the removal.
                let replacement = rig.attach_as(&gone.name(), 2 * WIDTH, 2 * HEIGHT, ("Other", "Panel", "3"));
                assert_ne!(replacement, gone);
                fences.after_dispatch(&mut rig.state);
                sync(&mut rig, &mut viewer);
                assert_eq!((viewer.failed, viewer.stopped, viewer.ready), (2, 2, 0));
                assert!(ready(signal.as_raw_fd(), 0), "the removed display kept its fence watch");
                let (session, frame) = rig.state.captures.pending.pop().expect("the surviving share");
                assert_ne!(super::target(&session).unwrap().1.unwrap(), gone);
                frame.success(Transform::Normal, Vec::new(), Duration::ZERO);
                // The client kept its source and the test still holds the old Output.
                let _late = copier.create_session(&source, Options::empty(), &qh, ());
                sync(&mut rig, &mut viewer);
                assert_eq!((viewer.failed, viewer.stopped, viewer.ready), (2, 3, 1));

                // A headless screen reuses the Output itself when it
                // comes back. Only its newly advertised source may start.
                let new_source = viewer.sources.as_ref().unwrap().create_source(viewer.outputs.last().unwrap(), &qh, ());
                sync(&mut rig, &mut viewer);
                rig.state.plug_display(&replacement.name(), false).unwrap();
                rig.state.plug_display(&replacement.name(), true).unwrap();
                sync(&mut rig, &mut viewer);
                let _stale = copier.create_session(&new_source, Options::empty(), &qh, ());
                sync(&mut rig, &mut viewer);
                assert_eq!(viewer.stopped, 4, "a retained source followed a removed display");
                let fresh = viewer.sources.as_ref().unwrap().create_source(viewer.outputs.last().unwrap(), &qh, ());
                let _current = copier.create_session(&fresh, Options::empty(), &qh, ());
                sync(&mut rig, &mut viewer);
                assert_eq!(viewer.stopped, 4, "refused the new display's source");
                return;
            }

            if matches!(test, FrameTest::Reuse) {
                use super::Resource;
                // Only the wl_buffer identity matters here. Stand in for
                // two GPU targets with the buffers of two Wayland shares.
                let other = viewer.copier.as_ref().unwrap().create_session(&source, Options::empty(), &qh, ());
                let second = other.create_frame(&qh, ());
                let file = tempfile::tempfile().unwrap();
                file.set_len((WIDTH * HEIGHT * 4) as u64).unwrap();
                let pool = viewer.shm.as_ref().unwrap().create_pool(file.as_fd(), WIDTH * HEIGHT * 4, &qh, ());
                second.attach_buffer(&pool.create_buffer(0, WIDTH, HEIGHT, WIDTH * 4, Format::Xrgb8888, &qh, ()));
                second.capture();
                sync(&mut rig, &mut viewer);
                let captures = &mut rig.state.captures;
                let size = (WIDTH, HEIGHT).into();
                for (cast, (_, frame)) in captures.casts.iter_mut().zip(&captures.pending) {
                    cast.seen.targets.drawn_into = Some((frame.buffer(), OutputDamageTracker::new(size, 1.0, Transform::Normal), size, 1.0));
                }
                let buffer = captures.pending[0].1.buffer().id();
                super::drawn_by_another(&buffer, captures.casts.iter_mut().map(|c| &mut c.seen.targets));
                assert!(captures.casts[0].seen.targets.drawn_into.is_none());
                assert!(captures.casts[1].seen.targets.drawn_into.is_some());
                return;
            }

            let mut fences = crate::udev::CaptureFences::default();
            let idle = crate::render::IDLE_SAFETY;
            fences.after_dispatch(&mut rig.state);
            assert_eq!(fences.timeout(idle), idle, "a request waiting for damage cannot wake the loop");
            let captures = &mut rig.state.captures;
            let (session, frame) = captures.pending.pop().expect("the frame asked for");
            let FrameTest::Dmabuf { export, cancel } = test else {
                return switch_renderer(&frame, &file);
            };
            let size = (WIDTH, HEIGHT).into();
            captures.casts[0].seen.targets.drawn_into = Some((frame.buffer(), OutputDamageTracker::new(size, 1.0, Transform::Normal), size, 1.0));
            let (fd, mut signal) = UnixStream::pair().unwrap();
            captures.wait_for_gpu(Drawn { session, frame, sync: SyncPoint::from(TestFence(fd, export)), damage: Vec::new(), presented: Default::default() });
            fences.after_dispatch(&mut rig.state);
            assert_eq!(rig.state.captures.drawn.len(), 1, "told ready before the GPU was done");
            if export {
                assert_eq!(fences.timeout(idle), idle, "a pollable fence needs no timer");
            } else {
                assert!(fences.timeout(idle) <= Duration::from_millis(16));
                assert_eq!(fences.timeout(Duration::from_millis(1)), Duration::from_millis(1));
            }
            if cancel {
                asked.destroy();
                let next = share.create_frame(&qh, ());
                next.attach_buffer(&buffer);
                next.capture();
                sync(&mut rig, &mut viewer);
                assert!(rig.state.captures.casts[0].seen.targets.drawn_into.is_none(), "the next frame could reuse a buffer the GPU is still at");
                // One frame both times, but the replacement has no fd.
                // The old watch must close and the fallback must run.
                let (session, frame) = rig.state.captures.pending.pop().unwrap();
                let (fd, _other) = UnixStream::pair().unwrap();
                rig.state.captures.wait_for_gpu(Drawn { session, frame, sync: SyncPoint::from(TestFence(fd, false)), damage: Vec::new(), presented: Default::default() });
                fences.after_dispatch(&mut rig.state);
                assert!(ready(signal.as_raw_fd(), 0), "the cancelled frame's watch survived");
                assert!(fences.timeout(idle) <= Duration::from_millis(16));
                next.destroy();
                sync(&mut rig, &mut viewer);
                fences.after_dispatch(&mut rig.state);
                assert_eq!(viewer.ready, 0);
            } else {
                share.destroy();
                sync(&mut rig, &mut viewer);
                assert_eq!(viewer.ready, 0);
                signal.write_all(&[1]).unwrap();
                if export {
                    // The fd is readable, but calloop has not reported it.
                    // A check on every unrelated event would finish it here.
                    fences.after_dispatch(&mut rig.state);
                    assert_eq!(rig.state.captures.drawn.len(), 1);
                }
                rig.step();
                fences.after_dispatch(&mut rig.state);
                assert!(rig.state.captures.ended(), "a share waiting for its last frame was left alive");
                rig.state.forget_ended_captures();
                assert!(rig.state.captures.casts.is_empty());
                sync(&mut rig, &mut viewer);
                assert_eq!(viewer.ready, 1);
            }
            assert!(rig.state.captures.drawn.is_empty());
            assert_eq!(fences.timeout(idle), idle);
            assert!(ready(signal.as_raw_fd(), 0), "the fence watch survived the frame");
        });
    }
}
