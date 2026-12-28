//! A cache for storing the results of layout computation
use crate::geometry::Size;
use crate::style::AvailableSpace;
use crate::tree::{LayoutInput, LayoutOutput, RunMode, SizingMode};

#[cfg(all(feature = "alloc", not(feature = "std")))]
use alloc::boxed::Box;

/// Olo: eight entries plus the first measurement fit in the original cache.
const INLINE: usize = 8;
/// A flex item measured along both axes can need more than nine distinct inputs.
#[cfg(any(feature = "std", feature = "alloc"))]
const EXTRA: usize = 16;

/// Olo: what a node's layout was worked out in, besides its known size
/// and the space it had: its parent's size (what its percentages are
/// of), whether its own style's size counted, and whether its margins
/// may collapse. A result is only good for the same again. Without it a
/// child sized by a percentage, laid out once while its parent was being
/// measured (no height to be a part of: none), was handed that layout
/// back when the parent had its height: a terminal filling a pane came
/// out no taller than nothing after its window was laid out a second
/// time. (Later releases key the cache so; 0.9.0 doesn't.)
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct CacheContext {
    /// The parent's size, where it's known.
    pub parent_size: Size<Option<f32>>,
    /// Whether the node's own style's size counts.
    pub inherent_size: bool,
    /// Whether its top and bottom margins may collapse.
    pub collapsible: (bool, bool),
}

impl CacheContext {
    /// A context for trees that don't say (their results are told apart
    /// by known size and space alone, as before).
    pub const NONE: CacheContext = CacheContext { parent_size: Size { width: None, height: None }, inherent_size: true, collapsible: (false, false) };

    /// The context of a layout asked for with `inputs`.
    pub fn of(inputs: &LayoutInput) -> CacheContext {
        CacheContext {
            parent_size: inputs.parent_size,
            inherent_size: inputs.sizing_mode == SizingMode::InherentSize,
            collapsible: (inputs.vertical_margins_are_collapsible.start, inputs.vertical_margins_are_collapsible.end),
        }
    }
}

/// Cached intermediate layout results
#[derive(Debug, Clone, Copy, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub(crate) struct CacheEntry<T> {
    /// Olo: what else it was worked out in.
    context: CacheContext,
    /// The initial cached size of the node itself
    known_dimensions: Size<Option<f32>>,
    /// The initial cached size of the parent's node
    available_space: Size<AvailableSpace>,
    /// The cached size and baselines of the item
    content: T,
}

impl<T> CacheEntry<T> {
    /// Olo: an automatic dimension can measure the same as an explicit one
    /// while leaving a percentage child without a size to resolve against.
    /// Match definite constraints exactly. Two nearby widths can each
    /// be within an epsilon of a third without matching each other.
    fn matches(
        &self,
        context: CacheContext,
        known: Size<Option<f32>>,
        space: Size<AvailableSpace>,
    ) -> bool {
        self.context == context
            && self.known_dimensions == known
            && (known.width.is_some() || self.available_space.width == space.width)
            && (known.height.is_some() || self.available_space.height == space.height)
    }
}

type Measurement = Option<CacheEntry<Size<f32>>>;

/// Olo: a column can measure a child several times with the same known
/// width but different parent sizes and sizing modes. Let those answers
/// coexist. Overwriting one slot per width constraint made each level
/// repeat the work of every level below it.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
enum Measurements {
    /// The first nine results fit inline. On the tenth miss, reserve
    /// the first key to detect a repeating sequence of measurements.
    Inline { first: Measurement, next: u8, displaced: bool },
    /// Only nodes that needed the displaced measurement again get more room.
    #[cfg(any(feature = "std", feature = "alloc"))]
    Extended { more: Box<[Measurement; EXTRA]>, next: u8 },
}

/// Cached measurements and final layout for one node.
#[derive(Debug, Clone, PartialEq)]
#[cfg_attr(feature = "serde", derive(Serialize))]
pub struct Cache {
    final_layout_entry: Option<CacheEntry<LayoutOutput>>,
    measure_entries: [Measurement; INLINE],
    measurements: Measurements,
}

impl Default for Cache {
    fn default() -> Self {
        Self::new()
    }
}

impl Cache {
    /// Create a new empty cache
    pub const fn new() -> Self {
        Self {
            final_layout_entry: None,
            measure_entries: [None; INLINE],
            measurements: Measurements::Inline { first: None, next: 0, displaced: false },
        }
    }

    /// Try to retrieve a cached result from the cache
    #[inline]
    pub fn get(
        &self,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
    ) -> Option<LayoutOutput> {
        self.get_in(CacheContext::NONE, known_dimensions, available_space, run_mode)
    }

    /// Olo: [`Self::get`], for a result worked out in `context`.
    #[inline]
    pub fn get_in(
        &self,
        context: CacheContext,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
    ) -> Option<LayoutOutput> {
        match run_mode {
            RunMode::PerformLayout => self
                .final_layout_entry
                .as_ref()
                .filter(|entry| entry.matches(context, known_dimensions, available_space))
                .map(|e| e.content),
            RunMode::ComputeSize => {
                let other: &[Measurement] = match &self.measurements {
                    Measurements::Inline { displaced: true, .. } => &[],
                    Measurements::Inline { first, .. } => core::slice::from_ref(first),
                    #[cfg(any(feature = "std", feature = "alloc"))]
                    Measurements::Extended { more, .. } => &more[..],
                };
                self.measure_entries
                    .iter()
                    .map_while(Option::as_ref)
                    .chain(other.iter().map_while(Option::as_ref))
                    .find(|entry| entry.matches(context, known_dimensions, available_space))
                    .map(|entry| LayoutOutput::from_outer_size(entry.content))
            }
            RunMode::PerformHiddenLayout => None,
        }
    }

    /// Store a computed size in the cache
    pub fn store(
        &mut self,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
        layout_output: LayoutOutput,
    ) {
        self.store_in(CacheContext::NONE, known_dimensions, available_space, run_mode, layout_output)
    }

    /// Olo: [`Self::store`], for a result worked out in `context`.
    pub fn store_in(
        &mut self,
        context: CacheContext,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
        layout_output: LayoutOutput,
    ) {
        if run_mode == RunMode::ComputeSize {
            let tail: &mut [Measurement] = match &mut self.measurements {
                Measurements::Inline { displaced: true, .. } => &mut [],
                Measurements::Inline { first, .. } => core::slice::from_mut(first),
                #[cfg(any(feature = "std", feature = "alloc"))]
                Measurements::Extended { more, .. } => &mut more[..],
            };
            let mut entries = self.measure_entries.iter_mut().chain(tail).flatten();
            if let Some(old) = entries.find(|e| e.matches(context, known_dimensions, available_space)) {
                *old = CacheEntry { context, known_dimensions, available_space, content: layout_output.size };
                return;
            }
        }
        self.insert_after_miss(context, known_dimensions, available_space, run_mode, layout_output)
    }

    /// TaffyView calls this only after a lookup misses.
    pub(crate) fn insert_after_miss(
        &mut self,
        context: CacheContext,
        known_dimensions: Size<Option<f32>>,
        available_space: Size<AvailableSpace>,
        run_mode: RunMode,
        layout_output: LayoutOutput,
    ) {
        match run_mode {
            RunMode::PerformLayout => {
                // Start counting misses again after each layout so a
                // series of resizes alone never triggers an allocation.
                match &mut self.measurements {
                    Measurements::Inline { next, displaced, .. } => {
                        *next = 0;
                        *displaced = false;
                    }
                    #[cfg(any(feature = "std", feature = "alloc"))]
                    Measurements::Extended { .. } => {}
                }
                self.final_layout_entry = Some(CacheEntry { context, known_dimensions, available_space, content: layout_output })
            }
            RunMode::ComputeSize => {
                self.store_measurement(CacheEntry { context, known_dimensions, available_space, content: layout_output.size });
            }
            RunMode::PerformHiddenLayout => {}
        }
    }

    fn store_measurement(&mut self, entry: CacheEntry<Size<f32>>) {
        match &mut self.measurements {
            Measurements::Inline { first, next, displaced } => {
                // On a second pass, cycle through the eight slots after
                // the first. A build without an allocator uses all nine.
                if *next as usize > INLINE {
                    *displaced = cfg!(any(feature = "std", feature = "alloc"));
                    *next = if *displaced { 1 } else { 0 };
                }
                #[cfg(any(feature = "std", feature = "alloc"))]
                if *displaced
                    && matches!(first, Some(old) if old.matches(entry.context, entry.known_dimensions, entry.available_space))
                {
                    self.measurements = Self::extend(entry);
                    return;
                }
                if *next == 0 {
                    *first = Some(entry);
                } else {
                    self.measure_entries[*next as usize - 1] = Some(entry);
                }
                *next += 1;
            }
            #[cfg(any(feature = "std", feature = "alloc"))]
            Measurements::Extended { more, next } => {
                let index = *next as usize;
                if index < INLINE {
                    self.measure_entries[index] = Some(entry);
                } else {
                    more[index - INLINE] = Some(entry);
                }
                *next = ((index + 1) % (INLINE + EXTRA)) as u8;
            }
        }
    }

    #[cfg(any(feature = "std", feature = "alloc"))]
    #[cold]
    fn extend(entry: CacheEntry<Size<f32>>) -> Measurements {
        let mut more = Box::new([None; EXTRA]);
        more[0] = Some(entry);
        Measurements::Extended { more, next: (INLINE + 1) as u8 }
    }

    /// Olo: forgets the final layout kept, so the next is worked out again
    /// (its children were laid out since for other sizes: see
    /// `TaffyView::compute_child_layout`).
    pub(crate) fn forget_final_layout(&mut self) {
        self.final_layout_entry = None;
    }

    /// Clear all cache entries and reports clear operation outcome ([`ClearState`])
    pub fn clear(&mut self) -> ClearState {
        if self.is_empty() {
            return ClearState::AlreadyEmpty;
        }
        *self = Self::new();
        ClearState::Cleared
    }

    /// Returns true if all cache entries are None, else false
    pub fn is_empty(&self) -> bool {
        self.final_layout_entry.is_none() && matches!(self.measurements, Measurements::Inline { first: None, .. })
    }
}

/// Clear operation outcome. See [`Cache::clear`]
pub enum ClearState {
    /// Cleared some values
    Cleared,
    /// Everything was already cleared
    AlreadyEmpty,
}

#[test]
fn replacing_a_measurement_keeps_the_other_parent_size() {
    let mut cache = Cache::new();
    let mode = RunMode::ComputeSize;
    let space = Size { width: AvailableSpace::MaxContent, height: AvailableSpace::MaxContent };
    let parent = CacheContext { parent_size: Size { width: Some(240.0), height: None }, ..CacheContext::NONE };
    let original = LayoutOutput::from_outer_size(Size { width: 120.0, height: 10.0 });
    cache.store(Size::NONE, space, mode, original);
    for height in [20.0, 40.0, 60.0] {
        let result = LayoutOutput::from_outer_size(Size { width: 120.0, height });
        cache.store_in(parent, Size::NONE, space, mode, result);
        assert_eq!(cache.get_in(parent, Size::NONE, space, mode).unwrap().size, result.size);
        assert_eq!(cache.get(Size::NONE, space, mode).unwrap().size, original.size);
    }
}

#[test]
fn replacing_a_nearby_measurement_updates_its_constraints() {
    let mut cache = Cache::new();
    let mode = RunMode::ComputeSize;
    let space = |width| Size { width: AvailableSpace::Definite(width), height: AvailableSpace::MaxContent };
    let left = 0.5;
    let right = left + f32::EPSILON;
    for (width, height) in [(left + f32::EPSILON / 2.0, 10.0), (left, 20.0), (right, 60.0)] {
        let result = LayoutOutput::from_outer_size(Size { width, height });
        cache.store(Size::NONE, space(width), mode, result);
    }
    assert_eq!(cache.get(Size::NONE, space(left), mode).unwrap().size.height, 20.0);
    assert_eq!(cache.get(Size::NONE, space(right), mode).unwrap().size.height, 60.0);
}

#[test]
fn a_resize_cannot_reveal_an_old_answer_for_an_adjacent_width() {
    let mut cache = Cache::new();
    let measure = RunMode::ComputeSize;
    let space = |width| Size { width: AvailableSpace::Definite(width), height: AvailableSpace::MaxContent };
    let size = |width, height| LayoutOutput::from_outer_size(Size { width, height });
    let left = 0.5;
    let middle = left + f32::EPSILON / 2.0;
    let right = left + f32::EPSILON;
    for (width, height) in [(10.0, 10.0), (left, 10.0), (right, 60.0), (middle, 30.0), (right, 20.0)] {
        cache.store(Size::NONE, space(width), measure, size(width, height));
    }
    cache.store(Size::NONE, space(10.0), RunMode::PerformLayout, size(10.0, 10.0));
    for width in [11.0, 12.0] {
        cache.store(Size::NONE, space(width), measure, size(width, 15.0));
    }
    assert_eq!(cache.get(Size::NONE, space(right), measure).unwrap().size.height, 20.0);
    assert_eq!(cache.get(Size::NONE, space(middle), measure).unwrap().size.height, 30.0);
}
