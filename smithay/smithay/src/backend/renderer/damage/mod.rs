//! Helper for effective output damage tracking
//!
//! # Why use this implementation
//!
//! The [`OutputDamageTracker`] in combination with the [`RenderElement`] trait
//! can help you to reduce resource consumption by tracking what elements have
//! been damaged and only redraw the damaged parts on an output.
//!
//! It does so by keeping track of the last used [`CommitCounter`] for all provided
//! [`RenderElement`]s and queries the element for new damage on each call to [`render_output`](OutputDamageTracker::render_output) or [`damage_output`](OutputDamageTracker::damage_output).
//!
//! Additionally the damage tracker will automatically generate damage in the following situations:
//! - Current geometry for elements entering the output
//! - Current and last known geometry for moved elements (includes z-index changes)
//! - Last known geometry for elements no longer present
//!
//! Elements fully occluded by opaque regions as defined by elements higher in the stack are skipped.
//! The actual action taken by the damage tracker can be inspected from the returned [`RenderElementStates`].
//!
//! You can initialize it with a static output by using [`OutputDamageTracker::new`] or
//! allow it to track a specific [`Output`] with [`OutputDamageTracker::from_output`].
//!
//! See the [`renderer::element`](crate::backend::renderer::element) module for more information
//! about how to use [`RenderElement`].
//!
//! # How to use it
//!
//! ```no_run
//! # use smithay::{
//! #     backend::renderer::{Color32F, DebugFlags, Frame, ImportMem, Renderer, Texture, TextureFilter, sync::SyncPoint, test::{DummyRenderer, DummyFramebuffer}},
//! #     utils::{Buffer, Physical, Rectangle, Size},
//! # };
//! use smithay::{
//!     backend::{
//!         allocator::Fourcc,
//!         renderer::{
//!             damage::OutputDamageTracker,
//!             element::{
//!                 Kind,
//!                 memory::{MemoryRenderBuffer, MemoryRenderBufferRenderElement},
//!             }
//!         },
//!     },
//!     utils::{Point, Transform},
//! };
//! use std::time::{Duration, Instant};
//!
//! const WIDTH: i32 = 10;
//! const HEIGHT: i32 = 10;
//! # let mut renderer = DummyRenderer::default();
//! # let mut framebuffer = DummyFramebuffer;
//! # let buffer_age = 0;
//!
//! // Initialize a new damage tracker for a static output
//! let mut damage_tracker = OutputDamageTracker::new((800, 600), 1.0, Transform::Normal);
//!
//! // Initialize a buffer to render
//! let mut memory_buffer = MemoryRenderBuffer::new(Fourcc::Argb8888, (WIDTH, HEIGHT), 1, Transform::Normal, None);
//!
//! let mut last_update = Instant::now();
//!
//! loop {
//!     let now = Instant::now();
//!     if now.duration_since(last_update) >= Duration::from_secs(3) {
//!         let mut render_context = memory_buffer.render();
//!
//!         render_context.draw(|_buffer| {
//!             // Update the changed parts of the buffer
//!
//!             // Return the updated parts
//!             Result::<_, ()>::Ok(vec![Rectangle::from_size((WIDTH, HEIGHT).into())])
//!         });
//!
//!         last_update = now;
//!     }
//!
//!     // Create a render element from the buffer
//!     let location = Point::from((100.0, 100.0));
//!     let render_element =
//!         MemoryRenderBufferRenderElement::from_buffer(&mut renderer, location, &memory_buffer, None, None, None, Kind::Unspecified)
//!         .expect("Failed to upload memory to gpu");
//!
//!     // Render the output
//!     damage_tracker
//!         .render_output(
//!             &mut renderer,
//!             &mut framebuffer,
//!             buffer_age,
//!             &[render_element],
//!             [0.8, 0.8, 0.9, 1.0],
//!         )
//!         .expect("failed to render the output");
//! }
//! ```

use std::{
    collections::{HashMap, VecDeque},
    ops::Range,
    sync::Once,
};

use indexmap::IndexMap;
use smallvec::{SmallVec, smallvec};
use tracing::{info_span, instrument, trace, warn};

use crate::{
    backend::renderer::{Frame, element::RenderElementPresentationState},
    output::{Output, OutputModeSource, OutputNoMode},
    utils::{Buffer as BufferCoords, Physical, Rectangle, Scale, Size, Transform, user_data::UserDataMap},
};

use super::{
    Color32F,
    element::{Element, Id, RenderElement, RenderElementState, RenderElementStates},
    sync::SyncPoint,
    utils::CommitCounter,
};

use super::{Renderer, Texture};

mod shaper;

use shaper::DamageShaper;

const MAX_AGE: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq)]
struct ElementInstanceState {
    last_src: Rectangle<f64, BufferCoords>,
    last_geometry: Rectangle<i32, Physical>,
    last_transform: Transform,
    last_alpha: f32,
    last_z_index: usize,
    last_is_framebuffer_effect: bool,
    // Changing an opaque hint can expose or hide the whole background
    // under this layer even if the client damaged only one pixel.
    last_covers_group: bool,
}

impl ElementInstanceState {
    #[inline]
    fn new(element: &impl Element, scale: Scale<f64>, z_index: usize) -> Self {
        Self {
            last_src: element.src(),
            last_geometry: element.geometry(scale),
            last_transform: element.transform(),
            last_alpha: element.alpha(),
            last_z_index: z_index,
            last_is_framebuffer_effect: element.is_framebuffer_effect(),
            last_covers_group: element.covers_group(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
struct ElementState {
    // Two copies of the same element can show different commits.
    last_instances: SmallVec<[(ElementInstanceState, CommitCounter); 1]>,
}

#[derive(Debug, Default)]
struct RendererState {
    transform: Option<Transform>,
    size: Option<Size<i32, Physical>>,
    scale: Option<Scale<f64>>,
    elements: IndexMap<Id, ElementState>,
    effects_cache: HashMap<Id, UserDataMap>,
    old_damage: VecDeque<Vec<Rectangle<i32, Physical>>>,
    opaque_regions: Vec<Rectangle<i32, Physical>>,
    clear_color: Option<Color32F>,
}

/// Damage tracker for a single output
#[derive(Debug)]
pub struct OutputDamageTracker {
    mode: OutputModeSource,
    last_state: RendererState,
    damage_shaper: DamageShaper,
    damage: Vec<Rectangle<i32, Physical>>,
    element_damage: Vec<Rectangle<i32, Physical>>,
    opaque_regions: Vec<Rectangle<i32, Physical>>,
    opaque_regions_index: Vec<Range<usize>>,
    element_damage_index: Vec<usize>,
    element_opaque_regions: Vec<Rectangle<i32, Physical>>,
    element_visible_area_workhouse: Vec<Rectangle<i32, Physical>>,
    span: tracing::Span,
}

/// Errors thrown by [`OutputDamageTracker::render_output`]
#[derive(thiserror::Error)]
pub enum Error<E: std::error::Error> {
    /// The provided [`Renderer`] returned an error
    #[error(transparent)]
    Rendering(E),
    /// The given [`Output`] has no mode set
    #[error(transparent)]
    OutputNoMode(#[from] OutputNoMode),
}

/// Represents the result from rendering the output
#[derive(Debug)]
pub struct RenderOutputResult<'a> {
    /// Holds the sync point of the rendering operation
    pub sync: SyncPoint,
    /// Holds the damage from the rendering operation
    pub damage: Option<&'a Vec<Rectangle<i32, Physical>>>,
    /// Holds the render element states
    pub states: RenderElementStates,
}

impl RenderOutputResult<'_> {
    fn skipped(states: RenderElementStates) -> Self {
        Self {
            sync: SyncPoint::signaled(),
            damage: None,
            states,
        }
    }
}

impl<E: std::error::Error> std::fmt::Debug for Error<E> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Rendering(err) => std::fmt::Debug::fmt(err, f),
            Error::OutputNoMode(err) => std::fmt::Debug::fmt(err, f),
        }
    }
}

impl OutputDamageTracker {
    /// Initialize a static [`OutputDamageTracker`]
    pub fn new(
        size: impl Into<Size<i32, Physical>>,
        scale: impl Into<Scale<f64>>,
        transform: Transform,
    ) -> Self {
        Self {
            mode: OutputModeSource::Static {
                size: size.into(),
                scale: scale.into(),
                transform,
            },
            last_state: Default::default(),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            element_damage_index: Default::default(),
            element_opaque_regions: Default::default(),
            element_visible_area_workhouse: Default::default(),
            span: info_span!("renderer_damage"),
        }
    }

    /// Initialize a new [`OutputDamageTracker`] from an [`Output`]
    ///
    /// The renderer will keep track of changes to the [`Output`]
    /// and handle size and scaling changes automatically on the
    /// next call to [`render_output`](OutputDamageTracker::render_output)
    pub fn from_output(output: &Output) -> Self {
        Self {
            mode: OutputModeSource::Auto(output.downgrade()),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            element_damage_index: Default::default(),
            element_opaque_regions: Default::default(),
            element_visible_area_workhouse: Default::default(),
            last_state: Default::default(),
            span: info_span!("renderer_damage", output = output.name()),
        }
    }

    /// Initialize a new [`OutputDamageTracker`] from an [`OutputModeSource`].
    ///
    /// This should only be used when trying to support both static and automatic output mode
    /// sources. For known modes use [`OutputDamageTracker::new`] or
    /// [`OutputDamageTracker::from_output`] instead.
    pub fn from_mode_source(output_mode_source: impl Into<OutputModeSource>) -> Self {
        Self {
            mode: output_mode_source.into(),
            span: info_span!("render_damage"),
            damage_shaper: Default::default(),
            damage: Default::default(),
            element_damage: Default::default(),
            element_opaque_regions: Default::default(),
            opaque_regions: Default::default(),
            opaque_regions_index: Default::default(),
            element_damage_index: Default::default(),
            element_visible_area_workhouse: Default::default(),
            last_state: Default::default(),
        }
    }

    /// Whether this output already shows the picture described by a
    /// damage-only pass and its clear colour. The caller must also match
    /// the renderer and colour space. Compare the visible stack,
    /// including every instance of each element and its commit. Never
    /// reuse a backdrop effect across targets.
    pub fn shows_picture(&self, picture: &Self, clear: Color32F) -> bool {
        let shown = &self.last_state;
        let wanted = &picture.last_state;
        shown.clear_color == Some(clear)
            && shown.size.is_some()
            && shown.size == wanted.size
            && shown.scale == wanted.scale
            && shown.transform == Some(Transform::Normal)
            && shown.transform == wanted.transform
            && shown.opaque_regions == wanted.opaque_regions
            && shown.elements == wanted.elements
            && shown.elements.values().all(|e| {
                e.last_instances
                    .iter()
                    .all(|(i, _)| !i.last_is_framebuffer_effect)
            })
    }

    /// Get the [`OutputModeSource`] of the [`OutputDamageTracker`]
    pub fn mode(&self) -> &OutputModeSource {
        &self.mode
    }

    /// Render this output with the provided [`Renderer`]
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, elements, clear_color))]
    #[profiling::function]
    pub fn render_output<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        age: usize,
        elements: &[E],
        clear_color: impl Into<Color32F>,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let clear_color = clear_color.into();
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        // This will hold all the damage we need for this rendering step
        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            Some(clear_color),
            &mut render_elements,
            None,
        );

        if self.damage.is_empty() {
            trace!("no damage, skipping rendering");
            return Ok(RenderOutputResult::skipped(states));
        }

        self.render_output_internal(renderer, framebuffer, &render_elements, clear_color, states)
    }

    /// Render this output with the provided [`Renderer`] and provided states.
    ///
    /// Note: This is meant for cases, where rendering should happen with a different
    /// age value, but `damage_output` was used previously to reflect some internal
    /// damage tracking.
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, elements, clear_color, states))]
    #[profiling::function]
    pub fn render_output_with_states<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        age: usize,
        elements: &[E],
        clear_color: impl Into<Color32F>,
        states: RenderElementStates,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let clear_color = clear_color.into();
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        // This will hold all the damage we need for this rendering step
        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let _ = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            Some(clear_color),
            &mut render_elements,
            Some(&states),
        );

        if self.damage.is_empty() {
            trace!("no damage, skipping rendering");
            return Ok(RenderOutputResult::skipped(states));
        }

        self.render_output_internal(renderer, framebuffer, &render_elements, clear_color, states)
    }

    /// Damage this output and return the damage without actually rendering the difference
    ///
    /// - `elements` for this output in front-to-back order
    #[instrument(level = "trace", parent = &self.span, skip(elements))]
    #[profiling::function]
    pub fn damage_output<'a, 'e, E>(
        &'a mut self,
        age: usize,
        elements: &'e [E],
    ) -> Result<(Option<&'a Vec<Rectangle<i32, Physical>>>, RenderElementStates), OutputNoMode>
    where
        E: Element,
    {
        let (output_size, output_scale, output_transform) = self.mode.clone().try_into()?;

        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        // We have to apply to output transform to the output size so that the intersection
        // tests in damage_output_internal produces the correct results and do not crop
        // damage with the wrong size
        let output_geo = Rectangle::from_size(output_transform.transform_size(output_size));

        let mut render_elements: Vec<&E> = Vec::with_capacity(elements.len());
        let states = self.damage_output_internal(
            age,
            elements,
            output_scale,
            output_transform,
            output_geo,
            self.last_state.clear_color,
            &mut render_elements,
            None,
        );

        if self.damage.is_empty() {
            Ok((None, states))
        } else {
            // (Olo) Nothing was drawn, so no buffer shows these elements
            // (`shows_picture`), and the next one drawn is drawn whole.
            self.last_state.clear_color = None;
            Ok((Some(&self.damage), states))
        }
    }

    #[allow(clippy::too_many_arguments)]
    #[profiling::function]
    fn damage_output_internal<'a, E>(
        &mut self,
        age: usize,
        elements: &'a [E],
        output_scale: Scale<f64>,
        output_transform: Transform,
        output_geo: Rectangle<i32, Physical>,
        clear_color: Option<Color32F>,
        render_elements: &mut Vec<&'a E>,
        with_states: Option<&RenderElementStates>,
    ) -> RenderElementStates
    where
        E: Element,
    {
        self.damage.clear();
        self.opaque_regions.clear();
        self.opaque_regions_index.clear();
        self.element_damage_index.clear();

        let mut element_render_states = RenderElementStates {
            states: HashMap::with_capacity(elements.len()),
        };

        // we have to take the element damage to be able to move it around
        let mut element_damage = std::mem::take(&mut self.element_damage);

        let mut element_visible_area_workhouse = std::mem::take(&mut self.element_visible_area_workhouse);
        let mut render_element_z_index = 0;
        let mut has_effect = false;
        let mut covered_updates = SmallVec::<[(&Id, CommitCounter); 4]>::new();
        for element in elements.iter() {
            let element_id = element.id();
            let element_loc = element.geometry(output_scale).loc;

            // First test if the element overlaps with the output
            // if not we can skip it
            let element_output_geometry = match element.geometry(output_scale).intersection(output_geo) {
                Some(geo) => geo,
                None => continue,
            };

            // Then test if the element is completely hidden behind opaque regions
            element_visible_area_workhouse.clear();
            element_visible_area_workhouse.push(element_output_geometry);
            element_visible_area_workhouse = Rectangle::subtract_rects_many_in_place(
                element_visible_area_workhouse,
                self.opaque_regions.iter().copied(),
            );
            let element_visible_area = element_visible_area_workhouse
                .iter()
                .fold(0usize, |acc, item| acc + (item.size.w * item.size.h) as usize);

            // No need to draw a completely hidden element
            if element_visible_area == 0 {
                // We allow multiple instance of a single element, so do not
                // override the state if we already have one
                if !element_render_states.states.contains_key(element_id) {
                    element_render_states
                        .states
                        .insert(element_id.clone(), RenderElementState::skipped());
                }
                continue;
            }

            let instance = ElementInstanceState::new(element, output_scale, render_element_z_index);
            let element_geometry = instance.last_geometry;
            let element_last_state = self.last_state.elements.get(element.id());
            let last_commit = element_last_state.and_then(|state| {
                state
                    .last_instances
                    .iter()
                    .find_map(|(old, commit)| (*old == instance).then_some(*commit))
            });
            let element_is_framebuffer_effect = instance.last_is_framebuffer_effect;

            has_effect |= element_is_framebuffer_effect;
            self.element_damage_index.push(self.damage.len());
            if last_commit.is_none() {
                if let Some(intersection) = element_geometry.intersection(output_geo) {
                    self.damage.push(intersection);
                }
                if let Some(state) = element_last_state {
                    self.damage.extend(
                        state
                            .last_instances
                            .iter()
                            .filter_map(|(i, _)| i.last_geometry.intersection(output_geo)),
                    );
                }
            } else {
                // A backdrop effect can sample pixels behind an opaque region. Otherwise
                // a change wholly behind another window can wait until the cover moves.
                // One opaque rectangle leaves at most four visible pieces. Keep
                // more fragmented scenes on the original path so extra work stays
                // linear in the number of updates, however many windows overlap.
                let check_visibility = !has_effect
                    && element_last_state.is_some_and(|s| s.last_instances.len() == 1)
                    && element_visible_area_workhouse.len() <= 4
                    && element_visible_area_workhouse.as_slice() != [element_output_geometry];
                // Take the commit before querying damage. A later commit must
                // still be visible next time, even if this frame gets skipped.
                let sampled = check_visibility.then(|| element.current_commit());
                let mut covered = false;
                for mut rect in element.damage_since(output_scale, last_commit) {
                    rect.loc += element_loc;
                    if let Some(rect) = rect.intersection(output_geo) {
                        if check_visibility
                            && !element_visible_area_workhouse.iter().any(|v| v.overlaps(rect))
                        {
                            covered = true;
                        } else {
                            self.damage.push(rect);
                        }
                    }
                }
                if let Some(commit) = sampled.filter(|_| covered && self.damage.is_empty()) {
                    covered_updates.push((element_id, commit));
                }
            }

            let element_opaque_regions_start_index = self.opaque_regions.len();
            let element_opaque_regions = element
                .opaque_regions(output_scale)
                .into_iter()
                .map(|mut region| {
                    region.loc += element_loc;
                    region
                })
                .filter_map(|geo| geo.intersection(output_geo));
            self.opaque_regions.extend(element_opaque_regions);
            let element_opaque_regions_end_index = self.opaque_regions.len();
            self.opaque_regions_index
                .push(element_opaque_regions_start_index..element_opaque_regions_end_index);

            render_element_z_index += 1;
            render_elements.push(element);

            if let Some(state) = element_render_states.states.get_mut(element_id) {
                if matches!(state.presentation_state, RenderElementPresentationState::Skipped) {
                    *state = RenderElementState::rendered(element_visible_area);
                } else {
                    state.visible_area += element_visible_area;
                }
                if element_is_framebuffer_effect {
                    // if we have multiple instance of the same Id, we need to force a call
                    // to `capture_framebuffer` before both `draw`-calls, as we can't rely on the cache.
                    static WARN_ONCE: Once = Once::new();
                    WARN_ONCE.call_once(|| {
                        warn!("Duplicated FramebufferEffect element. Re-capturing every frame");
                    });
                    state.needs_capture = true;
                }
            } else {
                element_render_states.states.insert(
                    element_id.clone(),
                    RenderElementState::rendered(element_visible_area),
                );
            }
        }
        std::mem::swap(
            &mut self.element_visible_area_workhouse,
            &mut element_visible_area_workhouse,
        );

        let mut force_effect_redraw = false;

        // A visible ID can lose one of its copies. The pass above handles changes
        // at a matching z-index, but never visits a slot that disappeared.
        for (id, state) in &self.last_state.elements {
            let visible = element_render_states
                .states
                .get(id)
                .is_some_and(|s| s.presentation_state != RenderElementPresentationState::Skipped);
            if visible && state.last_instances.len() == 1 {
                continue;
            }
            for (instance, _) in &state.last_instances {
                if visible
                    && render_elements
                        .get(instance.last_z_index)
                        .is_some_and(|e| e.id() == id)
                {
                    continue;
                }
                if let Some(rect) = instance.last_geometry.intersection(output_geo) {
                    force_effect_redraw = true;
                    self.damage.push(rect);
                }
            }
        }

        // damage regions no longer covered by opaque regions
        element_damage.clear();
        element_damage.extend_from_slice(&self.last_state.opaque_regions);
        element_damage =
            Rectangle::subtract_rects_many_in_place(element_damage, self.opaque_regions.iter().copied());
        if element_damage.iter().any(|rect| !rect.is_empty()) {
            force_effect_redraw = true;
        }
        self.damage.extend_from_slice(&element_damage);

        // we no longer need the element damage, return it so that we can
        // re-use its allocation next time
        std::mem::swap(&mut self.element_damage, &mut element_damage);

        if self.last_state.size != Some(output_geo.size)
            || self.last_state.transform != Some(output_transform)
            || self.last_state.clear_color != clear_color
        {
            // The output geometry or transform changed, so just damage everything
            trace!(
                previous_geometry = ?self.last_state.size,
                current_geometry = ?output_geo.size,
                previous_transform = ?self.last_state.transform,
                current_transform = ?output_transform,
                previous_clear_color = ?self.last_state.clear_color,
                current_clear_color = ?clear_color,
                "Output geometry, transform or clear color changed, damaging whole output geometry");
            self.damage.clear();
            self.damage.push(output_geo);
            force_effect_redraw = true;
        }

        // for backdrop elements check if anything below them changed and add full-damage, if it did.
        for (z_index, element) in render_elements
            .iter()
            .enumerate()
            .rev()
            .filter(|(_, e)| e.is_framebuffer_effect())
        {
            let damage_index = if force_effect_redraw {
                0
            } else {
                self.element_damage_index[z_index]
            };
            let opaque_regions_index = if force_effect_redraw {
                self.opaque_regions.len()
            } else {
                self.opaque_regions_index[z_index].start
            };
            let element_geometry = element.geometry(output_scale);
            // SAFETY: render_elements only contains elements overlapping with the output geometry
            let intersection = element_geometry.intersection(output_geo).unwrap();
            let element_state = element_render_states.states.get_mut(element.id()).unwrap();
            let with_element_state = with_states
                .as_ref()
                .and_then(|states| states.states.get(element.id()));

            if element_state.needs_capture
                || with_element_state.is_some_and(|state| state.needs_capture)
                || self
                    .damage
                    .iter()
                    .skip(damage_index)
                    .any(|d| d.overlaps(intersection))
            {
                element_state.needs_capture = true;
                self.damage.push(intersection);
                // also drop all opaque regions on top, so they don't block re-drawing below the blur element
                for region in self.opaque_regions.iter_mut().take(opaque_regions_index) {
                    // we want to leave `self.opaque_regions_index` intact,
                    // fixing it up would be very involved, so lets do the next best thing
                    // and keep at least part of the opaque region, if possible.
                    *region = Rectangle::subtract_rect(*region, intersection)
                        .into_iter()
                        .next()
                        .unwrap_or_default();
                }
            }
        }

        // That is all completely new damage, which we need to store for subsequent renders
        let mut new_damage = self.damage.clone();
        new_damage.shrink_to_fit();

        // We now add old damage states, if we have an age value
        if age > 0 && self.last_state.old_damage.len() >= age {
            trace!("age of {} recent enough, using old damage", age);
            // We do not need even older states anymore
            self.last_state.old_damage.truncate(age);
            self.damage
                .extend(self.last_state.old_damage.iter().take(age - 1).flatten().copied());
        } else {
            trace!(
                "no old damage available, re-render everything. age: {} old_damage len: {}",
                age,
                self.last_state.old_damage.len(),
            );
            // we still truncate the old damage to prevent growing
            // indefinitely in case we are continuously called with
            // an age of 0
            self.last_state.old_damage.truncate(MAX_AGE);
            // just damage everything, if we have no damage
            self.damage.clear();
            self.damage.push(output_geo);
        };

        // Optimize the damage for rendering

        // Clamp all rectangles to the bounds removing the ones without intersection.
        self.damage.retain_mut(|rect| {
            if let Some(intersected) = rect.intersection(output_geo) {
                *rect = intersected;
                true
            } else {
                false
            }
        });

        self.damage_shaper.shape_damage(&mut self.damage);

        if self.damage.is_empty() {
            // Remember the commits after checking every instance. Otherwise repeated
            // hidden updates outlive the surface's damage history and force a repaint.
            // No buffer changed hands, so keep the output's age history intact.
            for (id, commit) in covered_updates {
                if let Some(state) = self.last_state.elements.get_mut(id)
                    && let [(_, last)] = state.last_instances.as_mut_slice()
                {
                    *last = commit;
                }
            }
            trace!("nothing damaged, exiting early");
            return element_render_states;
        }

        let mut new_elements_state = std::mem::take(&mut self.last_state.elements);
        new_elements_state.clear();
        new_elements_state.reserve(render_elements.len());
        let new_elements_state =
            render_elements
                .iter()
                .enumerate()
                .fold(new_elements_state, |mut map, (z_index, elem)| {
                    let id = elem.id();
                    let instance = ElementInstanceState::new(*elem, output_scale, z_index);
                    let picture = (instance, elem.current_commit());
                    if let Some(state) = map.get_mut(id) {
                        state.last_instances.push(picture);
                    } else {
                        map.insert(
                            id.clone(),
                            ElementState {
                                last_instances: smallvec![picture],
                            },
                        );
                    }

                    map
                });

        self.last_state
            .effects_cache
            .retain(|id, _| new_elements_state.contains_key(id));
        self.last_state.size = Some(output_geo.size);
        self.last_state.scale = Some(output_scale);
        self.last_state.transform = Some(output_transform);
        self.last_state.elements = new_elements_state;
        self.last_state.old_damage.push_front(new_damage);
        self.last_state.opaque_regions.clear();
        self.last_state
            .opaque_regions
            .extend(self.opaque_regions.iter().copied());
        self.last_state.opaque_regions.shrink_to_fit();
        self.last_state.clear_color = clear_color;

        element_render_states
    }

    #[instrument(level = "trace", parent = &self.span, skip(renderer, framebuffer, render_elements, clear_color, states))]
    #[profiling::function]
    fn render_output_internal<E, R>(
        &mut self,
        renderer: &mut R,
        framebuffer: &mut R::Framebuffer<'_>,
        render_elements: &[E],
        clear_color: Color32F,
        states: RenderElementStates,
    ) -> Result<RenderOutputResult<'_>, Error<R::Error>>
    where
        E: RenderElement<R>,
        R: Renderer,
        R::TextureId: Texture,
    {
        let (output_size, output_scale, output_transform) =
            std::convert::TryInto::<(Size<i32, Physical>, Scale<f64>, Transform)>::try_into(&self.mode)?;
        // Output transform is specified in surface-rotation, so inversion gives us the
        // render transform for the output itself.
        let output_transform = output_transform.invert();

        trace!(
            "rendering with damage {:?} and opaque regions {:?}",
            self.damage, self.opaque_regions
        );

        let olo_t = std::time::Instant::now();
        let render_res = (|| {
            // we have to take the element damage to be able to move it around
            let mut element_damage = std::mem::take(&mut self.element_damage);
            let mut element_opaque_regions = std::mem::take(&mut self.element_opaque_regions);
            let olo_begin = std::time::Instant::now();
            let mut frame = renderer.render(framebuffer, output_size, output_transform)?;
            // (Olo: what makes a frame slow, named: a step over 4 ms.)
            if olo_begin.elapsed() > std::time::Duration::from_millis(4) {
                tracing::warn!(
                    took_ms = olo_begin.elapsed().as_secs_f64() * 1000.0,
                    "slow frame: beginning it"
                );
            }

            element_damage.clear();
            element_damage.extend_from_slice(&self.damage);
            element_damage =
                Rectangle::subtract_rects_many_in_place(element_damage, self.opaque_regions.iter().copied());

            trace!("clearing damage {:?}", element_damage);
            frame.clear(clear_color, &element_damage)?;

            let mut draws = 0;
            for (z_index, element) in render_elements.iter().rev().enumerate() {
                let element_id = element.id();
                let element_geometry = element.geometry(output_scale);

                element_damage.clear();
                element_damage.extend(
                    self.damage
                        .iter()
                        .filter_map(|d| d.intersection(element_geometry)),
                );

                let element_opaque_regions_range =
                    self.opaque_regions_index.iter().rev().nth(z_index).unwrap();
                element_damage = Rectangle::subtract_rects_many_in_place(
                    element_damage,
                    self.opaque_regions[..element_opaque_regions_range.start]
                        .iter()
                        .copied(),
                );
                if !element_damage.is_empty()
                    && let Some(group) = element.opacity_group()
                {
                    let above = render_elements[..render_elements.len() - 1 - z_index]
                        .iter()
                        .rev();
                    element_damage = group.clip(element_damage, above, output_scale);
                }
                element_damage.iter_mut().for_each(|d| {
                    d.loc -= element_geometry.loc;
                });

                if element_damage.is_empty() {
                    trace!(
                        "skipping rendering element {:?} with geometry {:?}, no damage",
                        element_id, element_geometry
                    );
                    continue;
                }

                element_opaque_regions.clear();
                element_opaque_regions.extend(
                    self.opaque_regions[element_opaque_regions_range.start..element_opaque_regions_range.end]
                        .iter()
                        .copied()
                        .map(|mut rect| {
                            rect.loc -= element_geometry.loc;
                            rect
                        }),
                );

                trace!(
                    "rendering element {:?} with geometry {:?} and damage {:?}",
                    element_id, element_geometry, element_damage,
                );

                let element_src = element.src();
                if states
                    .element_render_state(element_id.clone())
                    .is_some_and(|state| state.needs_capture)
                {
                    let cache = self
                        .last_state
                        .effects_cache
                        .entry(element_id.clone())
                        .or_default();
                    element.capture_framebuffer(&mut frame, element_src, element_geometry, cache)?;
                }

                let olo_draw = std::time::Instant::now();
                element.draw(
                    &mut frame,
                    element_src,
                    element_geometry,
                    &element_damage,
                    &element_opaque_regions,
                    self.last_state.effects_cache.get(element_id),
                )?;
                let took = olo_draw.elapsed();
                draws += 1;
                if took > std::time::Duration::from_millis(4) {
                    tracing::warn!(
                        ?element_id, ?element_geometry, src = ?element_src, kind = ?element.kind(),
                        rects = element_damage.len(), pixels = pixels(&element_damage),
                        took_ms = took.as_secs_f64() * 1000.0,
                        "slow frame: an element's draw"
                    );
                }
            }

            // return the element damage so that we can re-use the allocation
            std::mem::swap(&mut self.element_damage, &mut element_damage);
            std::mem::swap(&mut self.element_opaque_regions, &mut element_opaque_regions);
            crate::backend::renderer::phase("draws", olo_t);
            let olo_t = std::time::Instant::now();
            let finished = frame.finish();
            // The timings callback runs on the compositor thread too. Give it the
            // same duration as the log and account for its cost separately.
            let took = olo_t.elapsed();
            let total = if let Some(report) = super::PHASE_HOOK.get() {
                report("finish", took);
                olo_t.elapsed()
            } else {
                took
            };
            if total > std::time::Duration::from_millis(4) {
                tracing::warn!(
                    took_ms = took.as_secs_f64() * 1000.0,
                    hook_ms = total.saturating_sub(took).as_secs_f64() * 1000.0,
                    renderer = std::any::type_name::<R>(),
                    ?output_size,
                    draws,
                    rects = self.damage.len(),
                    pixels = pixels(&self.damage),
                    fence = finished.as_ref().is_ok_and(|sync| sync.contains_fence()),
                    "slow frame: finishing it"
                );
            }
            finished
        })();

        match render_res {
            Ok(sync) => Ok(RenderOutputResult {
                sync,
                damage: Some(&self.damage),
                states,
            }),
            Err(err) => {
                // if the rendering errors on us, we need to be prepared, that this whole buffer was partially updated and thus now unusable.
                // thus clean our old states before returning
                self.last_state = Default::default();
                Err(Error::Rendering(err))
            }
        }
    }
}

fn pixels(rects: &[Rectangle<i32, Physical>]) -> i64 {
    rects
        .iter()
        .map(|r| i64::from(r.size.w) * i64::from(r.size.h))
        .sum()
}

#[cfg(test)]
mod tests;
