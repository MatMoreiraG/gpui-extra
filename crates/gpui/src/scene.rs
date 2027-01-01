// todo("windows"): remove
#![cfg_attr(windows, allow(dead_code))]

mod bounds_tree;

use bounds_tree::BoundsTree;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::{
    AtlasTextureId, AtlasTile, Background, Bounds, Corners, Edges, Hsla, MultiStopGradient, Path,
    PathCurve, PathTile, Pixels, Point, ScaledPixels, TimedTransformation, TransformationMatrix,
    path::PathTiles, point, size,
};
use smallvec::SmallVec;
use std::{
    borrow::Cow, collections::VecDeque, fmt::Debug, iter::Peekable, ops::Range, rc::Rc, slice,
    time::Duration,
};

/// Order within a render-pass segment. Compare segments first when ordering
/// primitives from different parts of a scene.
pub type DrawOrder = u32;

/// The intersection of a rectangle and zero or more rounded ancestors.
/// Each ancestor retains its own bounds even when a descendant clips a smaller rectangle.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ContentMask<P: Clone + Debug + Default + PartialEq> {
    /// The rectangular intersection, used for early culling.
    pub bounds: Bounds<P>,
    rounded: Option<Rc<[RoundedClip<P>]>>,
}

// Instantiate the clip layout in the generated Metal header.
pub(crate) type ScaledRoundedClip = RoundedClip<ScaledPixels>;

/// One rounded rectangle in a content mask.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(C)]
pub struct RoundedClip<P: Clone + Debug + Default + PartialEq> {
    /// Original bounds of this ancestor's padding box.
    pub bounds: Bounds<P>,
    /// Radii of its inner edge.
    pub radii: Corners<P>,
}

/// A [`MultiStopGradient`]'s color stop beyond its second, as the renderers upload it.
/// It is the size of a [`RoundedClip`], so that a renderer can keep both in one buffer.
/// The layout is shared with the shaders.
#[derive(Clone, Copy, Debug, PartialEq)]
#[repr(C)]
pub struct GradientStop {
    /// The stop's color.
    pub color: Hsla,
    /// Where the stop is along the gradient.
    pub position: f32,
    /// How many stops of the same gradient follow this one. A float, because shaders
    /// that read this record as a clip get floats.
    pub following: f32,
    /// Fills the record up to the size of a clip.
    pub pad: [f32; 2],
}

/// Adds a gradient's stops beyond its second to `buffer`, and returns the background of
/// a primitive that paints the gradient from there.
pub(crate) fn store_gradient(
    buffer: &mut Vec<GradientStop>,
    gradient: &MultiStopGradient,
    opacity: f32,
) -> Background {
    if gradient.is_transparent() || opacity <= 0. {
        return Background::default();
    }
    let mut background = gradient.background.opacity(opacity);
    let count = gradient.more_stops.len();
    if count == 0 {
        background.gradient_stops = 0;
        return background;
    }
    let stops = gradient
        .more_stops
        .iter()
        .enumerate()
        .map(|(index, stop)| GradientStop {
            color: stop.color.opacity(opacity),
            position: stop.percentage,
            following: (count - 1 - index) as f32,
            pad: [0.; 2],
        });
    // Primitives painted in a row with one gradient share its stops, as they share clips.
    if buffer.len() < count
        || !buffer[buffer.len() - count..]
            .iter()
            .copied()
            .eq(stops.clone())
    {
        buffer.extend(stops);
    }
    background.gradient_stops = (buffer.len() - count) as u32 + 1;
    background
}

impl<P: Clone + Debug + Default + PartialEq> ContentMask<P> {
    /// A rectangular clip with no rounded edges.
    pub fn new(bounds: Bounds<P>) -> Self {
        Self {
            bounds,
            rounded: None,
        }
    }
}

impl ContentMask<Pixels> {
    /// A rounded rectangle, with radii constrained to its bounds.
    pub fn rounded(bounds: Bounds<Pixels>, radii: Corners<Pixels>) -> Self {
        let radii = radii
            .clamp_radii_for_quad_size(bounds.size)
            .map(|r| (*r).max(Pixels::ZERO));
        if radii == Corners::default() {
            return Self::new(bounds);
        }
        Self {
            bounds,
            rounded: Some(Rc::new([RoundedClip { bounds, radii }])),
        }
    }

    /// Whether the rectangular bounds describe the entire mask.
    pub fn is_rectangular(&self) -> bool {
        self.rounded.is_none()
    }

    /// Test the same corner circles as the renderer, in logical coordinates.
    pub fn contains(&self, point: &Point<Pixels>) -> bool {
        if !self.bounds.contains(point) {
            return false;
        }
        let Some(clips) = &self.rounded else {
            return true;
        };
        clips.iter().all(|clip| {
            let center = clip.bounds.center();
            let radius = match (point.x < center.x, point.y < center.y) {
                (true, true) => clip.radii.top_left,
                (false, true) => clip.radii.top_right,
                (false, false) => clip.radii.bottom_right,
                (true, false) => clip.radii.bottom_left,
            };
            let x = (point.x - clip.bounds.left()).min(clip.bounds.right() - point.x);
            let y = (point.y - clip.bounds.top()).min(clip.bounds.bottom() - point.y);
            let dx = (radius - x).0.max(0.);
            let dy = (radius - y).0.max(0.);
            dx * dx + dy * dy <= radius.0 * radius.0
        })
    }

    /// Intersect two masks without moving either set of corner centers.
    pub fn intersect(&self, other: &Self) -> Self {
        let rounded = match (&self.rounded, &other.rounded) {
            (None, clips) | (clips, None) => clips.clone(),
            (Some(a), Some(b)) => Some(a.iter().chain(b.iter()).copied().collect()),
        };
        Self {
            bounds: self.bounds.intersect(&other.bounds),
            rounded,
        }
    }

    pub(crate) fn scale_into(
        &self,
        factor: f32,
        clips: &mut Vec<RoundedClip<ScaledPixels>>,
    ) -> GpuContentMask {
        let mut mask = GpuContentMask::new(self.bounds.scale(factor));
        if let Some(rounded) = &self.rounded {
            let scaled = rounded.iter().map(|clip| RoundedClip {
                bounds: clip.bounds.scale(factor),
                radii: clip.radii.scale(factor),
            });
            // Consecutive primitives (in particular glyph runs) share the same range.
            if clips.len() < rounded.len()
                || !clips[clips.len() - rounded.len()..]
                    .iter()
                    .copied()
                    .eq(scaled.clone())
            {
                clips.extend(scaled);
            }
            mask.clip_start = (clips.len() - rounded.len()) as u32;
            mask.clip_count = rounded.len() as u32;
        }
        mask
    }
}

/// A primitive's rectangular clip and range in the owning scene's rounded clips.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
#[repr(C)]
pub struct GpuContentMask {
    /// The rectangular intersection, applied by the vertex shader.
    pub bounds: Bounds<ScaledPixels>,
    /// First rounded clip in the scene.
    pub clip_start: u32,
    /// Zero for the rectangular fast path.
    pub clip_count: u32,
}

impl GpuContentMask {
    /// A rectangular clip in device coordinates.
    pub fn new(bounds: Bounds<ScaledPixels>) -> Self {
        Self {
            bounds,
            clip_start: 0,
            clip_count: 0,
        }
    }

    fn rebase(&mut self, base: u32) {
        if self.clip_count != 0 {
            self.clip_start += base;
        }
    }
}

/// A boolean stored as a `u32` so that GPU-facing structs contain no
/// compiler-inserted padding bytes, which would be undefined behavior to
/// reinterpret as `&[u8]` when writing instance buffers. Guaranteed to be
/// `0` or `1` by construction; shaders read it as a `u32`/`uint`.
#[derive(Copy, Clone, Debug, Default, PartialEq, Eq)]
#[repr(transparent)]
pub struct PaddedBool32(u32);

impl From<bool> for PaddedBool32 {
    fn from(value: bool) -> Self {
        PaddedBool32(value as u32)
    }
}

impl PaddedBool32 {
    /// The wrapped boolean.
    pub fn as_bool(self) -> bool {
        self.0 != 0
    }
}

struct Layer {
    primitives: SmallVec<[Range<usize>; 1]>,
    bounds: Bounds<ScaledPixels>,
    max_kind: PrimitiveKind,
    max_shared_kind: PrimitiveKind,
    /// Whether a native view was painted in the layer, which then can't be
    /// drawn as one: what was painted after the view has to cover it.
    has_native_view: bool,
}

/// A Gaussian filter of the color painted before an element, in device pixels.
#[derive(Clone, Copy, Debug)]
pub struct BackdropBlur {
    /// The original shape, before clipping.
    pub bounds: Bounds<ScaledPixels>,
    /// Rectangular and rounded ancestor clips of the filtered output.
    pub content_mask: GpuContentMask,
    /// Corner radii of the original shape.
    pub corner_radii: Corners<ScaledPixels>,
    /// Gaussian standard deviation, as in CSS blur().
    pub radius: ScaledPixels,
    /// Fraction of the original color replaced by the filtered color.
    pub opacity: f32,
}

/// Four float4s for bounds, clip edges, corners and filter parameters, then
/// up to 96 pairs of Gaussian taps and a uint4 for the rounded clip range.
#[doc(hidden)]
pub type BackdropBlurPass = [[f32; 4]; 101];

impl BackdropBlur {
    fn key(&self) -> impl Eq {
        let Self {
            bounds,
            content_mask,
            corner_radii,
            radius,
            opacity,
        } = *self;
        (
            bounds,
            content_mask,
            corner_radii,
            radius,
            gpui_util::canonical_float_bits(opacity),
        )
    }

    /// Horizontal and vertical shader uniforms. Only the vertical pass clips
    /// to the shape. Its input needs extra rows above and below the clip.
    #[doc(hidden)]
    pub fn shader_passes(&self) -> [BackdropBlurPass; 2] {
        let Self {
            bounds,
            content_mask,
            corner_radii,
            radius,
            opacity,
        } = *self;
        let clip = bounds.intersect(&content_mask.bounds);
        let mut vertical = [[0.; 4]; 101];
        vertical[0] = [
            bounds.left().0,
            bounds.top().0,
            bounds.size.width.0,
            bounds.size.height.0,
        ];
        vertical[1] = [clip.left().0, clip.top().0, clip.right().0, clip.bottom().0];
        vertical[2] = [
            corner_radii.top_left.0,
            corner_radii.top_right.0,
            corner_radii.bottom_right.0,
            corner_radii.bottom_left.0,
        ];

        // Truncate at three sigma. Above 64 device pixels widen the sample
        // spacing to keep the full extent with a bounded number of reads.
        let sigma = radius.0.max(f32::MIN_POSITIVE);
        let spacing = (sigma / 64.).max(1.);
        let support = (3. * (sigma / spacing)).ceil() as usize;
        let weight = |i: usize| (-0.5 * (i as f32 * spacing / sigma).powi(2)).exp();
        let mut total = 1.;
        let mut count = 0;
        for i in (1..=support).step_by(2) {
            // Linear filtering combines adjacent taps at their weighted mean.
            let first = weight(i);
            let second = if i < support { weight(i + 1) } else { 0. };
            let pair = first + second;
            if pair == 0. {
                break;
            }
            let distance = (i as f32 + second / pair) * spacing;
            vertical[4 + count] = [0., distance, pair, 0.];
            count += 1;
            total += 2. * pair;
        }
        vertical[3] = [1. / total, count as f32, opacity, 1.];
        // Preserve the full integer range in the final uniform slot.
        vertical[100] = [
            f32::from_bits(content_mask.clip_start),
            f32::from_bits(content_mask.clip_count),
            0.,
            0.,
        ];
        let mut horizontal = vertical;
        horizontal[1][1] -= support as f32 * spacing;
        horizontal[1][3] += support as f32 * spacing;
        horizontal[3][3] = 0.;
        for tap in &mut horizontal[4..4 + count] {
            tap.swap(0, 1);
        }
        [horizontal, vertical]
    }
}

impl PartialEq for BackdropBlur {
    fn eq(&self, other: &Self) -> bool {
        self.key() == other.key()
    }
}

impl Eq for BackdropBlur {}

/// Work between two ordered segments. Recorded operations contain only the
/// request, never a texture or frame index, so cached views sample fresh pixels.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum RenderPassBoundary {
    /// Make the accumulated color available as a full-size, read-only texture
    /// before drawing the next segment, preserving the color unchanged.
    /// Effect variants can process this input into the next target here.
    /// The renderer may recycle the input after encoding the boundary.
    Backdrop,
    /// Filter the accumulated color before drawing the next segment.
    BackdropBlur(BackdropBlur),
    /// Start an opacity group: what follows is painted into a transparent layer
    /// of its own until the matching [`Self::EndGroup`]. A [`Self::Backdrop`] or
    /// [`Self::BackdropBlur`] inside the group sees only that layer.
    BeginGroup {
        /// The opacity of the layer as a whole. At 1 or more there is no layer,
        /// and at 0 or less nothing in the group is painted.
        opacity: f32,
    },
    /// End the innermost opacity group and composite its layer, once, over what
    /// the group started on. Ignored if no group is open.
    EndGroup,
}

#[derive(Clone, Copy)]
enum OpenGroup {
    /// Fully opaque, so it paints straight into its parent.
    Opaque,
    Layer {
        opacity: f32,
    },
    /// Invisible, itself or through an ancestor. Nothing reaches the scene.
    Hidden,
}

/// A boundary in a scene, and the state of the segment that follows it.
#[derive(Clone, Copy)]
struct SegmentStart {
    offsets: PrimitiveOffsets,
    boundary: RenderPassBoundary,
    group_depth: usize,
    group_opacity: f32,
}

/// Which color textures one segment uses, for renderers that can't sample their
/// presentation target. Textures are identified by index.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentTargets {
    /// The texture the segment draws into. `None` is the presentation target.
    pub target: Option<usize>,
    /// The texture the segment's boundary reads: the previous color for
    /// [`RenderPassBoundary::Backdrop`] and [`RenderPassBoundary::BackdropBlur`],
    /// or the layer being composited for [`RenderPassBoundary::EndGroup`].
    pub source: Option<usize>,
}

/// The textures a scene needs, and how its segments use them.
#[derive(Debug)]
pub struct TargetPlan {
    /// One entry for each of [`Scene::segments`].
    pub segments: SmallVec<[SegmentTargets; 1]>,
    /// How many full-size textures the plan refers to.
    pub texture_count: usize,
}

/// Absolute positions in the uploaded instance arrays. Draw orders and atlas
/// sorting are local to each segment, while instance indices span the frame.
#[derive(Clone, Copy, Default)]
struct PrimitiveOffsets {
    shadows: usize,
    quads: usize,
    paths: usize,
    underlines: usize,
    points: usize,
    monochrome_sprites: usize,
    subpixel_sprites: usize,
    polychrome_sprites: usize,
    surfaces: usize,
    native_views: usize,
}

/// One pass of a finished scene, including any work before its opaque draws.
pub struct SceneSegment<'a> {
    scene: &'a Scene,
    start: PrimitiveOffsets,
    end: PrimitiveOffsets,
    /// Only the first segment starts without a previous color texture.
    pub boundary: Option<RenderPassBoundary>,
    /// The last pass can draw directly into the presentation target.
    pub is_last: bool,
    /// How many opacity group layers this segment paints inside. At zero it
    /// paints onto the window.
    pub group_depth: usize,
    /// For [`RenderPassBoundary::EndGroup`], the opacity to composite the ended
    /// group's layer with. Otherwise 1.
    pub group_opacity: f32,
}

#[derive(Default)]
#[expect(missing_docs)]
pub struct Scene {
    boundaries: Vec<SegmentStart>,
    open_groups: Vec<OpenGroup>,
    /// How many of `open_groups` are [`OpenGroup::Hidden`].
    hidden_groups: usize,
    /// Transient buffer holding primitives only while nested layers are open.
    layer_primitives: Vec<Primitive>,
    primitive_bounds: BoundsTree,
    layer_stack: Vec<usize>,
    layers: VecDeque<Layer>,
    /// First-seen `(NativeViewId, HitboxId)` pairs in exact paint order, used by
    /// `keep_first_painted_native_views` when a native view is painted more than once.
    native_view_paint_order: SmallVec<[(NativeViewId, HitboxId); 4]>,
    pub rounded_clips: Vec<ScaledRoundedClip>,
    pub gradient_stops: Vec<GradientStop>,
    pub shadows: Vec<Shadow>,
    pub quads: Vec<Quad>,
    pub paths: Vec<PaintedPath>,
    pub underlines: Vec<Underline>,
    pub points: Vec<PaintedPoints>,
    pub monochrome_sprites: Vec<MonochromeSprite>,
    pub subpixel_sprites: Vec<SubpixelSprite>,
    pub polychrome_sprites: Vec<PolychromeSprite>,
    pub surfaces: Vec<PaintSurface>,
    pub native_views: Vec<PaintNativeView>,
    animations: Vec<SpriteAnimation>,
    /// Reusable scratch buffer for index-keyed sorting in [`Self::finish`].
    sort_keys: Vec<(u64, u32)>,
}

#[expect(missing_docs)]
impl Scene {
    /// Scale a logical mask and store its rounded clips for this scene.
    pub fn scale_content_mask(
        &mut self,
        mask: &ContentMask<Pixels>,
        factor: f32,
    ) -> GpuContentMask {
        mask.scale_into(factor, &mut self.rounded_clips)
    }

    /// The background of a [`Quad`] in this scene that paints `gradient`, with the
    /// gradient's stops beyond its second stored in this scene.
    pub fn gradient_background(
        &mut self,
        gradient: &MultiStopGradient,
        opacity: f32,
    ) -> Background {
        store_gradient(&mut self.gradient_stops, gradient, opacity)
    }

    pub fn clear(&mut self) {
        self.rounded_clips.clear();
        self.gradient_stops.clear();
        self.boundaries.clear();
        self.open_groups.clear();
        self.hidden_groups = 0;
        self.layer_primitives.clear();
        self.native_view_paint_order.clear();
        self.primitive_bounds.clear();
        self.layer_stack.clear();
        self.layers.clear();
        self.paths.clear();
        self.shadows.clear();
        self.quads.clear();
        self.underlines.clear();
        self.points.clear();
        self.monochrome_sprites.clear();
        self.subpixel_sprites.clear();
        self.polychrome_sprites.clear();
        self.surfaces.clear();
        self.native_views.clear();
        self.animations.clear();
    }

    /// How long the window may wait between presents of this scene while only
    /// its animations need a frame: `None` when nothing in it animates, and
    /// zero when an animation wants every frame.
    pub(crate) fn animation_frame_interval(&self) -> Option<Duration> {
        self.animations
            .iter()
            .map(|animation| {
                animation
                    .transformation
                    .min_frame_interval()
                    .unwrap_or_default()
            })
            .min()
    }

    /// Moves every animated sprite to its pose at `elapsed` time on the app's
    /// synced animation clock, without the scene being rebuilt.
    pub(crate) fn advance_animations(&mut self, elapsed: Duration) {
        for animation in &self.animations {
            let Some(sprite) = self.monochrome_sprites.get_mut(animation.sprite_index) else {
                continue;
            };
            let pose = animation.transformation.at(elapsed);
            sprite.transformation = pose.into_matrix(animation.center, animation.scale_factor);
            sprite.color = animation.base_color.opacity(pose.alpha_factor());
        }
    }

    pub fn len(&self) -> usize {
        self.shadows.len()
            + self.quads.len()
            + self.paths.len()
            + self.underlines.len()
            + self.points.len()
            + self.monochrome_sprites.len()
            + self.subpixel_sprites.len()
            + self.polychrome_sprites.len()
            + self.surfaces.len()
            + self.native_views.len()
    }

    pub fn push_layer(&mut self) {
        self.layer_stack.push(self.layers.len());
        self.layers.push_back(Layer {
            primitives: SmallVec::new(),
            bounds: Bounds::default(),
            max_kind: PrimitiveKind::Shadow,
            max_shared_kind: PrimitiveKind::NativeView,
            has_native_view: false,
        });
    }

    pub fn pop_layer(&mut self) {
        self.layer_stack.pop();
        if self.layer_stack.is_empty() {
            self.flush_layers();
        }
    }

    fn flush_layers(&mut self) {
        let layer_primitives = std::mem::take(&mut self.layer_primitives);
        while let Some(layer) = self.layers.pop_front() {
            self.insert_layer(layer, &layer_primitives);
        }
        self.layer_primitives = layer_primitives;
        self.layer_primitives.clear();
    }

    /// Apply a boundary. Opacity groups that need no layer don't split the scene,
    /// and boundaries inside an invisible group have nothing to act on.
    pub fn insert_render_pass_boundary(&mut self, boundary: RenderPassBoundary) {
        match boundary {
            RenderPassBoundary::Backdrop | RenderPassBoundary::BackdropBlur(_) => {
                if self.hidden_groups == 0 {
                    self.split_segment(boundary, 1.0);
                }
            }
            RenderPassBoundary::BeginGroup { opacity } => {
                let group = if self.hidden_groups == 0 && opacity >= 1.0 {
                    OpenGroup::Opaque
                } else if self.hidden_groups == 0 && opacity > 0.0 {
                    OpenGroup::Layer { opacity }
                } else {
                    OpenGroup::Hidden
                };
                self.open_groups.push(group);
                match group {
                    OpenGroup::Opaque => {}
                    OpenGroup::Layer { .. } => self.split_segment(boundary, 1.0),
                    OpenGroup::Hidden => self.hidden_groups += 1,
                }
            }
            RenderPassBoundary::EndGroup => match self.open_groups.pop() {
                Some(OpenGroup::Layer { opacity }) => self.split_segment(boundary, opacity),
                Some(OpenGroup::Hidden) => self.hidden_groups -= 1,
                Some(OpenGroup::Opaque) | None => {}
            },
        }
    }

    /// Split even empty passes. A boundary takes precedence over layer sorting,
    /// so close pending layers and resume only the ones still open.
    fn split_segment(&mut self, boundary: RenderPassBoundary, group_opacity: f32) {
        let depth = self.layer_stack.len();
        if depth != 0 {
            self.flush_layers();
            self.layer_stack.clear();
            for _ in 0..depth {
                self.push_layer();
            }
        }
        self.sort_segment();
        self.primitive_bounds.clear();
        let group_depth = self
            .open_groups
            .iter()
            .filter(|group| matches!(group, OpenGroup::Layer { .. }))
            .count();
        self.boundaries.push(SegmentStart {
            offsets: self.offsets(),
            boundary,
            group_depth,
            group_opacity,
        });
    }

    /// Assign a color texture to each segment that can't draw into the
    /// presentation target, reusing textures once their contents are consumed.
    pub fn plan_targets(&self) -> TargetPlan {
        fn allocate(free: &mut SmallVec<[usize; 4]>, count: &mut usize) -> usize {
            free.pop().unwrap_or_else(|| {
                *count += 1;
                *count - 1
            })
        }

        // The window's color can go to the presentation target once no later
        // backdrop needs to sample it.
        let mut window_backdrops =
            self.boundaries
                .iter()
                .filter(|start| match start.boundary {
                    RenderPassBoundary::Backdrop | RenderPassBoundary::BackdropBlur(_) => {
                        start.group_depth == 0
                    }
                    RenderPassBoundary::BeginGroup { opacity: _ }
                    | RenderPassBoundary::EndGroup => false,
                })
                .count();
        let mut free = SmallVec::new();
        let mut texture_count = 0;
        // The current color texture of the window and of each open group.
        let mut current = SmallVec::<[Option<usize>; 4]>::new();
        current.push((window_backdrops > 0).then(|| allocate(&mut free, &mut texture_count)));
        let mut segments = SmallVec::new();
        segments.push(SegmentTargets {
            target: current.last().copied().flatten(),
            source: None,
        });

        for start in &self.boundaries {
            let source = match start.boundary {
                RenderPassBoundary::Backdrop | RenderPassBoundary::BackdropBlur(_) => {
                    let mut to_presentation = false;
                    if start.group_depth == 0 {
                        window_backdrops -= 1;
                        to_presentation = window_backdrops == 0;
                    }
                    // Allocate before releasing, so a pass never samples its output.
                    let next = (!to_presentation).then(|| allocate(&mut free, &mut texture_count));
                    let previous = current.pop().flatten();
                    current.push(next);
                    free.extend(previous);
                    previous
                }
                RenderPassBoundary::BeginGroup { .. } => {
                    current.push(Some(allocate(&mut free, &mut texture_count)));
                    None
                }
                RenderPassBoundary::EndGroup => {
                    let layer = current.pop().flatten();
                    free.extend(layer);
                    layer
                }
            };
            segments.push(SegmentTargets {
                target: current.last().copied().flatten(),
                source,
            });
        }

        TargetPlan {
            segments,
            texture_count,
        }
    }

    fn offsets(&self) -> PrimitiveOffsets {
        PrimitiveOffsets {
            shadows: self.shadows.len(),
            quads: self.quads.len(),
            paths: self.paths.len(),
            underlines: self.underlines.len(),
            points: self.points.len(),
            monochrome_sprites: self.monochrome_sprites.len(),
            subpixel_sprites: self.subpixel_sprites.len(),
            polychrome_sprites: self.polychrome_sprites.len(),
            surfaces: self.surfaces.len(),
            native_views: self.native_views.len(),
        }
    }

    fn insert_layer(&mut self, layer: Layer, layer_primitives: &[Primitive]) {
        if layer.primitives.is_empty() {
            return;
        }
        if layer.has_native_view {
            self.insert_layer_around_native_views(layer, layer_primitives);
            return;
        }
        let order =
            self.primitive_bounds
                .insert(layer.bounds, layer.max_kind, layer.max_shared_kind);
        for range in layer.primitives {
            for primitive in &layer_primitives[range] {
                self.push_primitive(primitive, order);
            }
        }
    }

    /// Inserts a layer that a native view was painted in.
    ///
    /// A layer's primitives share one place in the drawing order, where they
    /// are drawn by kind and not in the order they were painted. A native
    /// view erases what is drawn before it, so the layer is inserted in parts:
    /// what was painted before each view, the view, and what was painted after.
    fn insert_layer_around_native_views(&mut self, layer: Layer, layer_primitives: &[Primitive]) {
        let mut part = Vec::new();
        for index in layer.primitives.into_iter().flatten() {
            let primitive = &layer_primitives[index];
            if primitive.kind() == PrimitiveKind::NativeView {
                self.insert_layer_part(&part);
                part.clear();
                self.insert_layer_part(&[primitive]);
            } else {
                part.push(primitive);
            }
        }
        self.insert_layer_part(&part);
    }

    fn insert_layer_part(&mut self, primitives: &[&Primitive]) {
        let Some(first) = primitives.first() else {
            return;
        };
        let mut bounds = first.clipped_bounds();
        let mut max_kind = PrimitiveKind::Shadow;
        let mut max_shared_kind = PrimitiveKind::NativeView;
        for primitive in primitives {
            let kind = primitive.kind();
            bounds = bounds.join(&primitive.clipped_bounds());
            max_kind = max_kind.max(kind);
            max_shared_kind = max_shared_kind.min(kind.max_shared_kind());
        }
        let order = self
            .primitive_bounds
            .insert(bounds, max_kind, max_shared_kind);
        for primitive in primitives {
            self.push_primitive(primitive, order);
        }
    }

    pub fn insert_primitive(&mut self, primitive: impl Into<Primitive>) {
        self.try_insert_primitive(Cow::Owned(primitive.into()));
    }

    /// Returns whether the primitive was kept, rather than clipped away.
    fn try_insert_primitive(&mut self, primitive: Cow<'_, Primitive>) -> bool {
        if self.hidden_groups != 0 {
            return false;
        }
        let clipped_bounds = primitive.clipped_bounds();
        if clipped_bounds.is_empty() {
            return false;
        }

        let kind = primitive.kind();
        if let Primitive::NativeView(native_view) = primitive.as_ref()
            && !self
                .native_view_paint_order
                .iter()
                .any(|(id, _)| *id == native_view.id)
        {
            self.native_view_paint_order
                .push((native_view.id, native_view.hitbox_id));
        }
        if let Some(&layer) = self.layer_stack.last() {
            let layer = &mut self.layers[layer];
            layer.bounds = layer.bounds.join(&clipped_bounds);
            layer.max_kind = layer.max_kind.max(kind);
            layer.max_shared_kind = layer.max_shared_kind.min(kind.max_shared_kind());
            layer.has_native_view |= kind == PrimitiveKind::NativeView;
            let index = self.layer_primitives.len();
            self.layer_primitives.push(primitive.into_owned());
            match layer.primitives.last_mut() {
                Some(range) if range.end == index => range.end += 1,
                _ => layer.primitives.push(index..index + 1),
            }
        } else {
            let order = self
                .primitive_bounds
                .insert(clipped_bounds, kind, kind.max_shared_kind());
            self.push_primitive(&primitive, order);
        }
        true
    }

    #[inline]
    fn push_primitive(&mut self, primitive: &Primitive, order: DrawOrder) {
        match primitive {
            Primitive::Shadow(shadow) => self.shadows.push(Shadow { order, ..*shadow }),
            Primitive::Quad(quad) => self.quads.push(Quad { order, ..*quad }),
            Primitive::Path(path) => {
                let mut path = path.clone();
                path.order = order;
                self.paths.push(path);
            }
            Primitive::Underline(underline) => self.underlines.push(Underline {
                order,
                ..*underline
            }),
            Primitive::Points(points) => {
                let mut points = points.clone();
                points.order = order;
                self.points.push(points);
            }
            Primitive::MonochromeSprite(sprite) => self
                .monochrome_sprites
                .push(MonochromeSprite { order, ..*sprite }),
            Primitive::SubpixelSprite(sprite) => self
                .subpixel_sprites
                .push(SubpixelSprite { order, ..*sprite }),
            Primitive::PolychromeSprite(sprite) => self
                .polychrome_sprites
                .push(PolychromeSprite { order, ..*sprite }),
            Primitive::Surface(surface) => {
                let mut surface = surface.clone();
                surface.order = order;
                self.surfaces.push(surface);
            }
            Primitive::NativeView(native_view) => self.native_views.push(PaintNativeView {
                order,
                ..*native_view
            }),
        }
    }

    pub(crate) fn replay_operations<C: Copy>(
        &mut self,
        mut operations: &[PaintOperation<C>],
        clips: &[RoundedClip<ScaledPixels>],
        gradient_stops: &[GradientStop],
        on_child: &mut impl FnMut(&mut Self, C),
    ) {
        // Cached records own their clips and gradient stops. Earlier draws may have
        // changed where they start in the scene.
        let base = self.rounded_clips.len() as u32;
        self.rounded_clips.extend_from_slice(clips);
        let stop_base = self.gradient_stops.len() as u32;
        self.gradient_stops.extend_from_slice(gradient_stops);
        while let [operation, rest @ ..] = operations {
            match operation {
                PaintOperation::Primitive(primitive) => {
                    self.try_insert_primitive(primitive.rebased(base, stop_base));
                    operations = rest;
                }
                PaintOperation::AnimatedSprite(sprite, animation) => {
                    let mut sprite = *sprite;
                    sprite.content_mask.rebase(base);
                    self.insert_animated_sprite(sprite, *animation);
                    operations = rest;
                }
                PaintOperation::FlatLayer(header) => {
                    let body_len = header.len as usize;
                    if self.layer_stack.is_empty() {
                        if body_len > 0 && self.hidden_groups == 0 {
                            let order = self.primitive_bounds.insert(
                                header.bounds,
                                header.max_kind,
                                header.max_shared_kind,
                            );
                            for op in &rest[..body_len] {
                                if let PaintOperation::Primitive(primitive) = op {
                                    self.push_primitive(&primitive.rebased(base, stop_base), order);
                                }
                            }
                        }
                        // Skip the layer body and its matching trailing EndLayer.
                        operations = &rest[body_len + 1..];
                    } else {
                        self.push_layer();
                        operations = rest;
                    }
                }
                PaintOperation::RenderPassBoundary(boundary) => {
                    let mut boundary = *boundary;
                    match &mut boundary {
                        RenderPassBoundary::BackdropBlur(blur) => blur.content_mask.rebase(base),
                        RenderPassBoundary::Backdrop
                        | RenderPassBoundary::BeginGroup { opacity: _ }
                        | RenderPassBoundary::EndGroup => {}
                    }
                    self.insert_render_pass_boundary(boundary);
                    operations = rest;
                }
                PaintOperation::StartLayer => {
                    self.push_layer();
                    operations = rest;
                }
                PaintOperation::EndLayer => {
                    self.pop_layer();
                    operations = rest;
                }
                PaintOperation::Child(child) => {
                    on_child(self, *child);
                    operations = rest;
                }
            }
        }
    }

    pub(crate) fn insert_animated_sprite(
        &mut self,
        mut sprite: MonochromeSprite,
        mut animation: SpriteAnimation,
    ) {
        sprite.animation = SpriteAnimationId(self.animations.len() as u32);
        animation.base_color = sprite.color;
        if self.try_insert_primitive(Cow::Owned(sprite.into())) {
            self.animations.push(animation);
        }
    }

    fn sort_segment(&mut self) {
        let start = self
            .boundaries
            .last()
            .map(|start| start.offsets)
            .unwrap_or_default();
        let keys = &mut self.sort_keys;
        sort_in_place(&mut self.shadows[start.shadows..], keys, |shadow| {
            (shadow.order, 0)
        });
        sort_in_place(&mut self.quads[start.quads..], keys, |quad| (quad.order, 0));
        self.paths[start.paths..].sort_by_key(|path| path.order);
        sort_in_place(
            &mut self.underlines[start.underlines..],
            keys,
            |underline| (underline.order, 0),
        );
        self.points[start.points..].sort_by_key(|points| points.order);
        sort_in_place(
            &mut self.monochrome_sprites[start.monochrome_sprites..],
            keys,
            |sprite| (sprite.order, sprite.tile.texture_id.index),
        );
        sort_in_place(
            &mut self.subpixel_sprites[start.subpixel_sprites..],
            keys,
            |sprite| (sprite.order, sprite.tile.texture_id.index),
        );
        sort_in_place(
            &mut self.polychrome_sprites[start.polychrome_sprites..],
            keys,
            |sprite| (sprite.order, sprite.tile.texture_id.index),
        );
        self.surfaces[start.surfaces..].sort_by_key(|surface| surface.order);
        self.native_views[start.native_views..].sort_by_key(|native_view| native_view.order);
    }

    pub fn finish(&mut self) {
        debug_assert!(self.layer_stack.is_empty(), "unbalanced scene layers");
        // Renderers rely on every layer being composited.
        while !self.open_groups.is_empty() {
            self.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        }
        self.sort_segment();
        self.keep_first_painted_native_views();

        // Sorting moved the sprites, so animations learn where theirs ended up.
        if !self.animations.is_empty() {
            for (index, sprite) in self.monochrome_sprites.iter().enumerate() {
                if let Some(animation) = self.animations.get_mut(sprite.animation.0 as usize) {
                    animation.sprite_index = index;
                }
            }
        }
    }

    /// Drops every occurrence of a native view but the one painted first,
    /// because a platform view can only be in one place.
    ///
    /// That is the occurrence whose hitbox takes the view's mouse input. It
    /// isn't always the first in the drawing order, which depends on what each
    /// occurrence overlaps.
    fn keep_first_painted_native_views(&mut self) {
        let native_views = &self.native_views;
        let is_repeated = native_views.iter().enumerate().any(|(index, native_view)| {
            native_views[..index]
                .iter()
                .any(|earlier| earlier.id == native_view.id)
        });
        if !is_repeated {
            return;
        }
        let first_painted = &self.native_view_paint_order;
        // This is the only instance array compacted after closing segments.
        let mut boundaries = self.boundaries.iter_mut().peekable();
        let mut visited = 0;
        let mut kept = 0;
        self.native_views.retain(|native_view| {
            let keep = first_painted.contains(&(native_view.id, native_view.hitbox_id));
            visited += 1;
            kept += usize::from(keep);
            while let Some(start) =
                boundaries.next_if(|start| start.offsets.native_views <= visited)
            {
                start.offsets.native_views = start.offsets.native_views.min(kept);
            }
            keep
        });
    }

    /// Iterate passes in paint order. An ordinary frame has one segment and
    /// needs no intermediate color target, even when it has no primitives.
    pub fn segments(&self) -> impl ExactSizeIterator<Item = SceneSegment<'_>> {
        (0..self.boundaries.len() + 1).map(|index| {
            let previous = index.checked_sub(1).map(|i| self.boundaries[i]);
            let next = self.boundaries.get(index);
            SceneSegment {
                scene: self,
                start: previous.map(|start| start.offsets).unwrap_or_default(),
                end: next.map_or_else(|| self.offsets(), |end| end.offsets),
                boundary: previous.map(|start| start.boundary),
                is_last: next.is_none(),
                group_depth: previous.map_or(0, |start| start.group_depth),
                group_opacity: previous.map_or(1.0, |start| start.group_opacity),
            }
        })
    }

    /// All batches in segment order, for consumers such as atlas preparation.
    /// Renderers should use [`Self::segments`] to process boundaries as well.
    #[cfg_attr(
        all(
            any(target_os = "linux", target_os = "freebsd"),
            not(any(feature = "x11", feature = "wayland"))
        ),
        allow(dead_code)
    )]
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + '_ {
        self.segments().flat_map(|segment| segment.batches())
    }
}

impl<'a> SceneSegment<'a> {
    /// The absolute range eligible for this segment's opaque prepass.
    pub fn quads(&self) -> Range<usize> {
        self.start.quads..self.end.quads
    }

    /// Batches index the original scene arrays, including after a boundary.
    pub fn batches(&self) -> impl Iterator<Item = PrimitiveBatch> + use<'a> {
        BatchIterator {
            shadows_start: self.start.shadows,
            shadows_iter: self.scene.shadows[self.start.shadows..self.end.shadows]
                .iter()
                .peekable(),
            quads_start: self.start.quads,
            quads_iter: self.scene.quads[self.start.quads..self.end.quads]
                .iter()
                .peekable(),
            paths_start: self.start.paths,
            paths_iter: self.scene.paths[self.start.paths..self.end.paths]
                .iter()
                .peekable(),
            underlines_start: self.start.underlines,
            underlines_iter: self.scene.underlines[self.start.underlines..self.end.underlines]
                .iter()
                .peekable(),
            points_start: self.start.points,
            points_iter: self.scene.points[self.start.points..self.end.points]
                .iter()
                .peekable(),
            monochrome_sprites_start: self.start.monochrome_sprites,
            monochrome_sprites_iter: self.scene.monochrome_sprites
                [self.start.monochrome_sprites..self.end.monochrome_sprites]
                .iter()
                .peekable(),
            subpixel_sprites_start: self.start.subpixel_sprites,
            subpixel_sprites_iter: self.scene.subpixel_sprites
                [self.start.subpixel_sprites..self.end.subpixel_sprites]
                .iter()
                .peekable(),
            polychrome_sprites_start: self.start.polychrome_sprites,
            polychrome_sprites_iter: self.scene.polychrome_sprites
                [self.start.polychrome_sprites..self.end.polychrome_sprites]
                .iter()
                .peekable(),
            surfaces_start: self.start.surfaces,
            surfaces_iter: self.scene.surfaces[self.start.surfaces..self.end.surfaces]
                .iter()
                .peekable(),
            native_views_start: self.start.native_views,
            native_views_iter: self.scene.native_views
                [self.start.native_views..self.end.native_views]
                .iter()
                .peekable(),
        }
    }
}

/// Sorts small `(key, index)` pairs instead of the primitives themselves, then moves each
/// primitive into place once. Primitives are large, so a comparison sort that shuffles them
/// directly spends most of its time copying. Ties keep insertion order, as `sort_by_key`
/// does, because the index is part of what is sorted.
fn sort_in_place<T: Copy>(
    primitives: &mut [T],
    keys: &mut Vec<(u64, u32)>,
    key: impl Fn(&T) -> (u32, u32),
) {
    if primitives.is_sorted_by_key(&key) {
        return;
    }
    keys.clear();
    keys.extend(primitives.iter().enumerate().map(|(index, primitive)| {
        let (major, minor) = key(primitive);
        ((major as u64) << 32 | minor as u64, index as u32)
    }));
    keys.sort_unstable();

    // `keys[target].1` is the source index for `target`. Follow each cycle of that
    // permutation, marking visited slots by pointing them at themselves.
    for start in 0..primitives.len() {
        if keys[start].1 as usize == start {
            continue;
        }
        let displaced = primitives[start];
        let mut target = start;
        loop {
            let source = keys[target].1 as usize;
            keys[target].1 = target as u32;
            if source == start {
                primitives[target] = displaced;
                break;
            }
            primitives[target] = primitives[source];
            target = source;
        }
    }
}

/// The depth step between consecutive quads in a frame with `quad_count` quads.
pub fn quad_depth_scale(quad_count: usize) -> f32 {
    let denominator = (quad_count.min((1 << 24) - 1) + 1).next_power_of_two();
    1.0 / denominator as f32
}

/// Maps a quad's index in [`Scene::quads`] to depth, with greater values closer.
pub fn quad_depth(quad_id: u32, scale: f32) -> f32 {
    ((quad_id + 1) as f32 * scale).min(1.0)
}

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd, Default)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
enum PrimitiveKind {
    Shadow,
    #[default]
    Quad,
    Path,
    Underline,
    Points,
    MonochromeSprite,
    SubpixelSprite,
    PolychromeSprite,
    Surface,
    NativeView,
}

impl PrimitiveKind {
    /// We guarantee that overlapping primitives are drawn in paint order.
    /// But, to improve GPU draw batching, the renderer sorts primitives that
    /// share a draw order by kind, then by atlas texture, and only then in
    /// paint order. So, a primitive can only share the draw order of the
    /// topmost primitive it overlaps if that primitive's kind is at most the
    /// one returned here. Otherwise, it needs a new draw order.
    fn max_shared_kind(self) -> Self {
        match self {
            Self::MonochromeSprite => Self::Points,
            Self::SubpixelSprite => Self::MonochromeSprite,
            Self::PolychromeSprite => Self::SubpixelSprite,
            kind @ (Self::Shadow
            | Self::Quad
            | Self::Path
            | Self::Underline
            | Self::Points
            | Self::Surface
            | Self::NativeView) => kind,
        }
    }
}

/// Precomputed summary for a non-nested layer whose body holds only non-empty,
/// non-native-view primitives, enabling single-pass replay without re-scanning bounds.
#[derive(Clone, Copy)]
pub(crate) struct FlatLayerHeader {
    bounds: Bounds<ScaledPixels>,
    max_kind: PrimitiveKind,
    max_shared_kind: PrimitiveKind,
    len: u32,
}

#[derive(Clone)]
pub(crate) enum PaintOperation<C = ()> {
    RenderPassBoundary(RenderPassBoundary),
    Primitive(Primitive),
    AnimatedSprite(MonochromeSprite, SpriteAnimation),
    StartLayer,
    FlatLayer(FlatLayerHeader),
    EndLayer,
    Child(C),
}

/// Tracks an open `StartLayer` while recording paint operations so non-nested
/// layers collapse to [`PaintOperation::FlatLayer`] in O(1) on `pop_layer`
/// without re-scanning recorded primitives.
#[derive(Clone, Copy)]
pub(crate) struct OpenLayer {
    start_ix: usize,
    bounds: Bounds<ScaledPixels>,
    max_kind: PrimitiveKind,
    max_shared_kind: PrimitiveKind,
    len: u32,
    flat: bool,
}

impl OpenLayer {
    #[inline]
    pub(crate) fn new(start_ix: usize) -> Self {
        Self {
            start_ix,
            bounds: Bounds::default(),
            max_kind: PrimitiveKind::Shadow,
            max_shared_kind: PrimitiveKind::NativeView,
            len: 0,
            flat: true,
        }
    }

    #[inline]
    pub(crate) fn invalidate(&mut self) {
        self.flat = false;
    }

    #[inline]
    pub(crate) fn record_primitive(
        &mut self,
        primitive: &Primitive,
        clipped_bounds: Bounds<ScaledPixels>,
    ) {
        if !self.flat {
            return;
        }
        let kind = primitive.kind();
        if kind == PrimitiveKind::NativeView {
            self.flat = false;
            return;
        }
        let Some(next_len) = self.len.checked_add(1) else {
            self.flat = false;
            return;
        };
        self.bounds = if self.len == 0 {
            clipped_bounds
        } else {
            self.bounds.join(&clipped_bounds)
        };
        self.max_kind = self.max_kind.max(kind);
        self.max_shared_kind = self.max_shared_kind.min(kind.max_shared_kind());
        self.len = next_len;
    }

    #[inline]
    pub(crate) fn finish<C>(self, operations: &mut [PaintOperation<C>]) {
        if self.flat {
            operations[self.start_ix] = PaintOperation::FlatLayer(FlatLayerHeader {
                bounds: self.bounds,
                max_kind: self.max_kind,
                max_shared_kind: self.max_shared_kind,
                len: self.len,
            });
        }
    }
}

#[derive(Clone)]
#[expect(missing_docs)]
pub enum Primitive {
    Shadow(Shadow),
    Quad(Quad),
    Path(PaintedPath),
    Underline(Underline),
    Points(PaintedPoints),
    MonochromeSprite(MonochromeSprite),
    SubpixelSprite(SubpixelSprite),
    PolychromeSprite(PolychromeSprite),
    Surface(PaintSurface),
    NativeView(PaintNativeView),
}

#[expect(missing_docs)]
impl Primitive {
    fn kind(&self) -> PrimitiveKind {
        match self {
            Primitive::Shadow(_) => PrimitiveKind::Shadow,
            Primitive::Quad(_) => PrimitiveKind::Quad,
            Primitive::Path(_) => PrimitiveKind::Path,
            Primitive::Underline(_) => PrimitiveKind::Underline,
            Primitive::Points(_) => PrimitiveKind::Points,
            Primitive::MonochromeSprite(_) => PrimitiveKind::MonochromeSprite,
            Primitive::SubpixelSprite(_) => PrimitiveKind::SubpixelSprite,
            Primitive::PolychromeSprite(_) => PrimitiveKind::PolychromeSprite,
            Primitive::Surface(_) => PrimitiveKind::Surface,
            Primitive::NativeView(_) => PrimitiveKind::NativeView,
        }
    }

    pub fn bounds(&self) -> &Bounds<ScaledPixels> {
        match self {
            Primitive::Shadow(shadow) => &shadow.bounds,
            Primitive::Quad(quad) => &quad.bounds,
            Primitive::Path(path) => &path.bounds,
            Primitive::Underline(underline) => &underline.bounds,
            Primitive::Points(points) => &points.bounds,
            Primitive::MonochromeSprite(sprite) => &sprite.bounds,
            Primitive::SubpixelSprite(sprite) => &sprite.bounds,
            Primitive::PolychromeSprite(sprite) => &sprite.bounds,
            Primitive::Surface(surface) => &surface.bounds,
            Primitive::NativeView(native_view) => &native_view.bounds,
        }
    }

    fn transformation(&self) -> TransformationMatrix {
        match self {
            Primitive::MonochromeSprite(sprite) => sprite.transformation,
            Primitive::SubpixelSprite(sprite) => sprite.transformation,
            Primitive::Shadow(_)
            | Primitive::Quad(_)
            | Primitive::Path(_)
            | Primitive::Underline(_)
            | Primitive::Points(_)
            | Primitive::PolychromeSprite(_)
            | Primitive::Surface(_)
            | Primitive::NativeView(_) => TransformationMatrix::unit(),
        }
    }

    pub(crate) fn clipped_bounds(&self) -> Bounds<ScaledPixels> {
        self.transformation()
            .transform_bounds(*self.bounds())
            .intersect(&self.content_mask().bounds)
    }

    /// Whether the primitive refers to gradient stops kept by its scene.
    fn has_gradient_stops(&self) -> bool {
        match self {
            Primitive::Quad(quad) => quad.background.gradient_stops != 0,
            // No public API paints these with a multi-stop gradient.
            Primitive::Path(_) => false,
            Primitive::Shadow(_)
            | Primitive::Underline(_)
            | Primitive::Points(_)
            | Primitive::MonochromeSprite(_)
            | Primitive::SubpixelSprite(_)
            | Primitive::PolychromeSprite(_)
            | Primitive::Surface(_)
            | Primitive::NativeView(_) => false,
        }
    }

    fn rebased(&self, base: u32, stop_base: u32) -> Cow<'_, Self> {
        let moves_clips = base != 0 && self.content_mask().clip_count != 0;
        let moves_stops = stop_base != 0 && self.has_gradient_stops();
        if !moves_clips && !moves_stops {
            return Cow::Borrowed(self);
        }
        let mut primitive = self.clone();
        let mask = match &mut primitive {
            Primitive::Shadow(shadow) => &mut shadow.content_mask,
            Primitive::Quad(quad) => &mut quad.content_mask,
            Primitive::Path(path) => &mut path.paint.content_mask,
            Primitive::Underline(underline) => &mut underline.content_mask,
            Primitive::Points(points) => &mut points.content_mask,
            Primitive::MonochromeSprite(sprite) => &mut sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &mut sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &mut sprite.content_mask,
            Primitive::Surface(surface) => &mut surface.content_mask,
            Primitive::NativeView(native_view) => &mut native_view.content_mask,
        };
        mask.rebase(base);
        if moves_stops && let Primitive::Quad(quad) = &mut primitive {
            quad.background.gradient_stops += stop_base;
        }
        Cow::Owned(primitive)
    }

    pub fn content_mask(&self) -> &GpuContentMask {
        match self {
            Primitive::Shadow(shadow) => &shadow.content_mask,
            Primitive::Quad(quad) => &quad.content_mask,
            Primitive::Path(path) => &path.paint.content_mask,
            Primitive::Underline(underline) => &underline.content_mask,
            Primitive::Points(points) => &points.content_mask,
            Primitive::MonochromeSprite(sprite) => &sprite.content_mask,
            Primitive::SubpixelSprite(sprite) => &sprite.content_mask,
            Primitive::PolychromeSprite(sprite) => &sprite.content_mask,
            Primitive::Surface(surface) => &surface.content_mask,
            Primitive::NativeView(native_view) => &native_view.content_mask,
        }
    }
}

#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
struct BatchIterator<'a> {
    shadows_start: usize,
    shadows_iter: Peekable<slice::Iter<'a, Shadow>>,
    quads_start: usize,
    quads_iter: Peekable<slice::Iter<'a, Quad>>,
    paths_start: usize,
    paths_iter: Peekable<slice::Iter<'a, PaintedPath>>,
    underlines_start: usize,
    underlines_iter: Peekable<slice::Iter<'a, Underline>>,
    points_start: usize,
    points_iter: Peekable<slice::Iter<'a, PaintedPoints>>,
    monochrome_sprites_start: usize,
    monochrome_sprites_iter: Peekable<slice::Iter<'a, MonochromeSprite>>,
    subpixel_sprites_start: usize,
    subpixel_sprites_iter: Peekable<slice::Iter<'a, SubpixelSprite>>,
    polychrome_sprites_start: usize,
    polychrome_sprites_iter: Peekable<slice::Iter<'a, PolychromeSprite>>,
    surfaces_start: usize,
    surfaces_iter: Peekable<slice::Iter<'a, PaintSurface>>,
    native_views_start: usize,
    native_views_iter: Peekable<slice::Iter<'a, PaintNativeView>>,
}

impl<'a> Iterator for BatchIterator<'a> {
    type Item = PrimitiveBatch;

    fn next(&mut self) -> Option<Self::Item> {
        let mut orders_and_kinds = [
            (
                self.shadows_iter.peek().map(|s| s.order),
                PrimitiveKind::Shadow,
            ),
            (self.quads_iter.peek().map(|q| q.order), PrimitiveKind::Quad),
            (
                self.paths_iter.peek().map(|path| path.order),
                PrimitiveKind::Path,
            ),
            (
                self.underlines_iter.peek().map(|u| u.order),
                PrimitiveKind::Underline,
            ),
            (
                self.points_iter.peek().map(|points| points.order),
                PrimitiveKind::Points,
            ),
            (
                self.monochrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::MonochromeSprite,
            ),
            (
                self.subpixel_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::SubpixelSprite,
            ),
            (
                self.polychrome_sprites_iter.peek().map(|s| s.order),
                PrimitiveKind::PolychromeSprite,
            ),
            (
                self.surfaces_iter.peek().map(|s| s.order),
                PrimitiveKind::Surface,
            ),
            (
                self.native_views_iter
                    .peek()
                    .map(|native_view| native_view.order),
                PrimitiveKind::NativeView,
            ),
        ];
        orders_and_kinds.sort_by_key(|(order, kind)| (order.unwrap_or(u32::MAX), *kind));

        let first = orders_and_kinds[0];
        let second = orders_and_kinds[1];
        let (batch_kind, max_order_and_kind) = if first.0.is_some() {
            (first.1, (second.0.unwrap_or(u32::MAX), second.1))
        } else {
            return None;
        };

        match batch_kind {
            PrimitiveKind::Shadow => {
                let shadows_start = self.shadows_start;
                let mut shadows_end = shadows_start + 1;
                self.shadows_iter.next();
                while self
                    .shadows_iter
                    .next_if(|shadow| (shadow.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    shadows_end += 1;
                }
                self.shadows_start = shadows_end;
                Some(PrimitiveBatch::Shadows(shadows_start..shadows_end))
            }
            PrimitiveKind::Quad => {
                let quads_start = self.quads_start;
                let mut quads_end = quads_start + 1;
                self.quads_iter.next();
                while self
                    .quads_iter
                    .next_if(|quad| (quad.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    quads_end += 1;
                }
                self.quads_start = quads_end;
                Some(PrimitiveBatch::Quads(quads_start..quads_end))
            }
            PrimitiveKind::Path => {
                let paths_start = self.paths_start;
                let mut paths_end = paths_start + 1;
                self.paths_iter.next();
                while self
                    .paths_iter
                    .next_if(|path| (path.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    paths_end += 1;
                }
                self.paths_start = paths_end;
                Some(PrimitiveBatch::Paths(paths_start..paths_end))
            }
            PrimitiveKind::Underline => {
                let underlines_start = self.underlines_start;
                let mut underlines_end = underlines_start + 1;
                self.underlines_iter.next();
                while self
                    .underlines_iter
                    .next_if(|underline| (underline.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    underlines_end += 1;
                }
                self.underlines_start = underlines_end;
                Some(PrimitiveBatch::Underlines(underlines_start..underlines_end))
            }
            PrimitiveKind::Points => {
                let points_start = self.points_start;
                let mut points_end = points_start + 1;
                self.points_iter.next();
                while self
                    .points_iter
                    .next_if(|points| (points.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    points_end += 1;
                }
                self.points_start = points_end;
                Some(PrimitiveBatch::Points(points_start..points_end))
            }
            PrimitiveKind::MonochromeSprite => {
                let texture_id = self.monochrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.monochrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.monochrome_sprites_iter.next();
                while self
                    .monochrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.monochrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::MonochromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::SubpixelSprite => {
                let texture_id = self.subpixel_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.subpixel_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.subpixel_sprites_iter.next();
                while self
                    .subpixel_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.subpixel_sprites_start = sprites_end;
                Some(PrimitiveBatch::SubpixelSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::PolychromeSprite => {
                let texture_id = self.polychrome_sprites_iter.peek().unwrap().tile.texture_id;
                let sprites_start = self.polychrome_sprites_start;
                let mut sprites_end = sprites_start + 1;
                self.polychrome_sprites_iter.next();
                while self
                    .polychrome_sprites_iter
                    .next_if(|sprite| {
                        (sprite.order, batch_kind) < max_order_and_kind
                            && sprite.tile.texture_id == texture_id
                    })
                    .is_some()
                {
                    sprites_end += 1;
                }
                self.polychrome_sprites_start = sprites_end;
                Some(PrimitiveBatch::PolychromeSprites {
                    texture_id,
                    range: sprites_start..sprites_end,
                })
            }
            PrimitiveKind::Surface => {
                let surfaces_start = self.surfaces_start;
                let mut surfaces_end = surfaces_start + 1;
                self.surfaces_iter.next();
                while self
                    .surfaces_iter
                    .next_if(|surface| (surface.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    surfaces_end += 1;
                }
                self.surfaces_start = surfaces_end;
                Some(PrimitiveBatch::Surfaces(surfaces_start..surfaces_end))
            }
            PrimitiveKind::NativeView => {
                let native_views_start = self.native_views_start;
                let mut native_views_end = native_views_start + 1;
                self.native_views_iter.next();
                while self
                    .native_views_iter
                    .next_if(|native_view| (native_view.order, batch_kind) < max_order_and_kind)
                    .is_some()
                {
                    native_views_end += 1;
                }
                self.native_views_start = native_views_end;
                Some(PrimitiveBatch::NativeViews(
                    native_views_start..native_views_end,
                ))
            }
        }
    }
}

#[derive(Debug)]
#[cfg_attr(
    all(
        any(target_os = "linux", target_os = "freebsd"),
        not(any(feature = "x11", feature = "wayland"))
    ),
    allow(dead_code)
)]
#[allow(missing_docs)]
pub enum PrimitiveBatch {
    Shadows(Range<usize>),
    Quads(Range<usize>),
    Paths(Range<usize>),
    Underlines(Range<usize>),
    /// A range of [`Scene::points`]. Renderers draw all of their sprites with one instanced draw.
    Points(Range<usize>),
    MonochromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    #[cfg_attr(target_os = "macos", allow(dead_code))]
    SubpixelSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    PolychromeSprites {
        texture_id: AtlasTextureId,
        range: Range<usize>,
    },
    Surfaces(Range<usize>),
    NativeViews(Range<usize>),
}

impl PrimitiveBatch {
    #[expect(missing_docs)]
    pub fn label(&self) -> String {
        match self {
            Self::Shadows(range) => format!("shadows ({})", range.len()),
            Self::Quads(range) => format!("quads ({})", range.len()),
            Self::Paths(range) => format!("paths ({})", range.len()),
            Self::Underlines(range) => format!("underlines ({})", range.len()),
            Self::Points(range) => format!("point runs ({})", range.len()),
            Self::MonochromeSprites { texture_id, range } => {
                format!(
                    "monochrome sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::SubpixelSprites { texture_id, range } => {
                format!(
                    "subpixel sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::PolychromeSprites { texture_id, range } => {
                format!(
                    "polychrome sprites ({}) on atlas {}",
                    range.len(),
                    texture_id.index
                )
            }
            Self::Surfaces(range) => format!("surfaces ({})", range.len()),
            Self::NativeViews(range) => format!("native views ({})", range.len()),
        }
    }
}

#[derive(Default, Debug, Copy, Clone)]
#[cfg_attr(test, derive(PartialEq))]
#[repr(C)]
#[expect(missing_docs)]
pub struct Quad {
    pub order: DrawOrder,
    pub border_style: BorderStyle,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub background: Background,
    pub border_color: Hsla,
    pub corner_radii: Corners<ScaledPixels>,
    pub border_widths: Edges<ScaledPixels>,
}

impl From<Quad> for Primitive {
    fn from(quad: Quad) -> Self {
        Primitive::Quad(quad)
    }
}

#[derive(Debug, Copy, Clone)]
#[cfg_attr(test, derive(PartialEq))]
#[repr(C)]
#[expect(missing_docs)]
pub struct Underline {
    pub order: DrawOrder,
    /// The requested thickness in device pixels, before `thickness` is rounded to whole device
    /// pixels. A wavy underline's period and amplitude scale with it, so the wave keeps its
    /// logical size at every scale factor.
    pub wave_thickness: ScaledPixels,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub color: Hsla,
    pub thickness: ScaledPixels,
    pub wavy: PaddedBool32,
}

impl From<Underline> for Primitive {
    fn from(underline: Underline) -> Self {
        Primitive::Underline(underline)
    }
}

#[derive(Debug, Copy, Clone)]
#[cfg_attr(test, derive(PartialEq))]
#[repr(C)]
#[expect(missing_docs)]
pub struct Shadow {
    pub order: DrawOrder,
    pub blur_radius: ScaledPixels,
    pub bounds: Bounds<ScaledPixels>,
    pub corner_radii: Corners<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub color: Hsla,
    pub shape_bounds: Bounds<ScaledPixels>,
    pub shape_corner_radii: Corners<ScaledPixels>,
    pub inset: PaddedBool32,
    pub pad: u32, // align to 8 bytes
}

impl From<Shadow> for Primitive {
    fn from(shadow: Shadow) -> Self {
        Primitive::Shadow(shadow)
    }
}

/// The outline of a [`PointSprite`].
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(C)]
pub enum PointShape {
    /// A disc with the sprite's radius.
    #[default]
    Circle = 0,
    /// An axis-aligned square whose sides are twice the sprite's radius.
    Square = 1,
}

/// An anti-aliased point, painted by [`crate::Window::paint_points`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PointSprite {
    /// The center, in the window's device pixels. It isn't snapped to the pixel grid.
    pub center: Point<ScaledPixels>,
    /// A circle's radius, or half of a square's side, in device pixels.
    pub radius: ScaledPixels,
    /// The fill color.
    pub color: Hsla,
    /// The outline.
    pub shape: PointShape,
}

impl PointSprite {
    /// Whether the sprite can paint anything.
    fn is_visible(&self) -> bool {
        let Self {
            center,
            radius,
            color,
            shape: _,
        } = *self;
        center.x.0.is_finite()
            && center.y.0.is_finite()
            && radius.0.is_finite()
            && radius.0 > 0.
            && color.a > 0.
    }

    /// The pixels the sprite can touch: its shape and half a pixel of anti-aliasing around it.
    /// The shaders draw the same rectangle.
    fn painted_bounds(&self) -> Bounds<ScaledPixels> {
        let extent = self.radius.0.max(0.5) + 0.5;
        Bounds {
            origin: point(
                ScaledPixels(self.center.x.0 - extent),
                ScaledPixels(self.center.y.0 - extent),
            ),
            size: size(ScaledPixels(2. * extent), ScaledPixels(2. * extent)),
        }
    }
}

/// One point as the renderers upload it. The layout is shared with the shaders.
#[derive(Debug, Clone, Copy)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PointInstance {
    pub center: Point<ScaledPixels>,
    pub radius: ScaledPixels,
    pub shape: PointShape,
    pub content_mask: GpuContentMask,
    pub color: Hsla,
}

/// The points of one [`crate::Window::paint_points`] call. They share a content mask and a place
/// in the drawing order, and are drawn in the order they were given.
#[derive(Debug, Clone)]
pub struct PaintedPoints {
    order: DrawOrder,
    bounds: Bounds<ScaledPixels>,
    content_mask: GpuContentMask,
    /// Shared, so that replaying a cached view doesn't copy the points.
    sprites: Rc<[PointSprite]>,
}

impl PaintedPoints {
    /// Groups `sprites` to be painted within `content_mask`. Sprites that can't paint anything
    /// are dropped: those with a center that isn't finite, a radius that isn't positive and
    /// finite, or a fully transparent color.
    pub fn new(
        sprites: impl IntoIterator<Item = PointSprite>,
        content_mask: GpuContentMask,
    ) -> Self {
        let mut bounds: Option<Bounds<ScaledPixels>> = None;
        let sprites = sprites
            .into_iter()
            .filter(PointSprite::is_visible)
            .inspect(|sprite| {
                let painted = sprite.painted_bounds();
                bounds = Some(bounds.map_or(painted, |bounds| bounds.join(&painted)));
            })
            .collect::<Rc<[_]>>();
        Self {
            order: 0,
            bounds: bounds.unwrap_or_default(),
            content_mask,
            sprites,
        }
    }

    /// The points, in paint order.
    pub fn sprites(&self) -> &[PointSprite] {
        &self.sprites
    }

    /// How many instances [`Self::append_to`] adds.
    pub fn sprite_count(&self) -> usize {
        self.sprites.len()
    }

    /// The clip shared by the points.
    pub fn content_mask(&self) -> GpuContentMask {
        self.content_mask
    }

    /// Appends one instance for each point, in paint order.
    pub fn append_to(&self, instances: &mut Vec<PointInstance>) {
        instances.extend(self.sprites.iter().map(|sprite| {
            let PointSprite {
                center,
                radius,
                color,
                shape,
            } = *sprite;
            PointInstance {
                center,
                radius,
                shape,
                content_mask: self.content_mask,
                color,
            }
        }));
    }
}

impl From<PaintedPoints> for Primitive {
    fn from(points: PaintedPoints) -> Self {
        Primitive::Points(points)
    }
}

/// The style of a border.
#[derive(Default, Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, JsonSchema)]
#[repr(C)]
pub enum BorderStyle {
    /// A solid border.
    #[default]
    Solid = 0,
    /// A dashed border.
    Dashed = 1,
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct MonochromeSprite {
    pub order: DrawOrder,
    pub animation: SpriteAnimationId,
    pub tile: AtlasTile,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub color: Hsla,
    pub transformation: TransformationMatrix,
}

/// Refers to an animation of the scene a sprite is inserted into.
///
/// A single `u32` so it fits the sprite's existing padding and leaves the
/// instance layout unchanged on every backend; renderers ignore it.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
#[repr(transparent)]
pub struct SpriteAnimationId(u32);

impl SpriteAnimationId {
    /// No animation.
    pub const NONE: Self = Self(u32::MAX);
}

impl Default for SpriteAnimationId {
    fn default() -> Self {
        Self::NONE
    }
}

/// A [`TimedTransformation`] the window applies to a sprite right before
/// every present, so the scene can be presented again without being redrawn.
#[derive(Copy, Clone, Debug)]
pub(crate) struct SpriteAnimation {
    transformation: TimedTransformation,
    center: Point<Pixels>,
    scale_factor: f32,
    base_color: Hsla,
    sprite_index: usize,
}

impl SpriteAnimation {
    pub(crate) fn new(
        transformation: TimedTransformation,
        center: Point<Pixels>,
        scale_factor: f32,
    ) -> Self {
        Self {
            transformation,
            center,
            scale_factor,
            base_color: Hsla::default(),
            sprite_index: usize::MAX,
        }
    }
}

impl From<MonochromeSprite> for Primitive {
    fn from(sprite: MonochromeSprite) -> Self {
        Primitive::MonochromeSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct SubpixelSprite {
    pub order: DrawOrder,
    pub pad: u32, // align to 8 bytes
    pub tile: AtlasTile,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub color: Hsla,
    pub transformation: TransformationMatrix,
}

impl From<SubpixelSprite> for Primitive {
    fn from(sprite: SubpixelSprite) -> Self {
        Primitive::SubpixelSprite(sprite)
    }
}

#[derive(Copy, Clone, Debug)]
#[repr(C)]
#[expect(missing_docs)]
pub struct PolychromeSprite {
    pub order: DrawOrder,
    pub pad: u32,
    pub tile: AtlasTile,
    pub grayscale: PaddedBool32,
    pub opacity: f32,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub corner_radii: Corners<ScaledPixels>,
}

impl From<PolychromeSprite> for Primitive {
    fn from(sprite: PolychromeSprite) -> Self {
        Primitive::PolychromeSprite(sprite)
    }
}

#[derive(Clone, Debug)]
#[allow(missing_docs)]
pub struct PaintSurface {
    pub order: DrawOrder,
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    pub image_buffer: objc2_core_foundation::CFRetained<objc2_core_video::CVPixelBuffer>,
}

impl From<PaintSurface> for Primitive {
    fn from(surface: PaintSurface) -> Self {
        Primitive::Surface(surface)
    }
}

/// Identifies a [`crate::Hitbox`] within its window.
#[derive(Copy, Clone, Debug, Eq, PartialEq, Hash)]
pub struct HitboxId(u64);

impl HitboxId {
    pub(crate) const FIRST: Self = Self(0);

    pub(crate) fn next(self) -> Self {
        Self(self.0.wrapping_add(1))
    }

    /// A placeholder for tests where the identity of the hitbox does not matter.
    #[cfg(any(test, feature = "test-support"))]
    pub const fn placeholder() -> Self {
        Self::FIRST
    }
}

/// Identifies a [`crate::NativeView`] within its window.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct NativeViewId(u64);

impl NativeViewId {
    pub(crate) const FIRST: Self = Self(0);

    pub(crate) fn next(self) -> Self {
        Self(self.0 + 1)
    }

    /// Makes an ID for a test that needs one without a window to attach a view to.
    #[cfg(any(test, feature = "test-support"))]
    pub fn for_test(id: u64) -> Self {
        Self(id)
    }
}

/// Where a platform view shows through the scene.
///
/// The view sits beneath the window's rendered content, so the renderer
/// erases everything painted earlier within these bounds, and everything
/// painted later covers the view. The view is therefore treated as opaque.
#[derive(Clone, Copy, Debug)]
pub struct PaintNativeView {
    /// The view's position among the scene's other primitives.
    pub order: DrawOrder,
    /// The view these bounds belong to.
    pub id: NativeViewId,
    /// The hitbox that decides whether a mouse position reaches the view.
    pub hitbox_id: HitboxId,
    /// Where the view is laid out, before clipping.
    pub bounds: Bounds<ScaledPixels>,
    /// The clip applied to the view.
    pub content_mask: GpuContentMask,
    /// The color to show where the view has not caught up with these bounds,
    /// or a transparent color for none.
    pub background: Hsla,
}

impl From<PaintNativeView> for Primitive {
    fn from(native_view: PaintNativeView) -> Self {
        Primitive::NativeView(native_view)
    }
}

#[derive(Clone, Copy, Debug)]
#[cfg_attr(test, derive(PartialEq))]
#[repr(C)]
#[expect(missing_docs)]
pub struct PathPaint {
    /// The path's bounds, in device pixels.
    pub bounds: Bounds<ScaledPixels>,
    pub content_mask: GpuContentMask,
    pub color: Background,
    pub even_odd: PaddedBool32,
    pub pad: u32, // align to 8 bytes
}

#[derive(Clone, Debug)]
#[cfg_attr(test, derive(PartialEq))]
#[expect(missing_docs)]
pub struct PaintedPath {
    order: DrawOrder,
    bounds: Bounds<ScaledPixels>,
    tiles: Rc<PathTiles>,
    paint: PathPaint,
}

#[expect(missing_docs)]
impl PaintedPath {
    /// Bins `path` into tiles, to be filled with `color` within `content_mask`.
    pub fn new(
        path: Path,
        scale_factor: f32,
        content_mask: GpuContentMask,
        color: Background,
    ) -> Self {
        let mut tiles = path.bin(scale_factor);
        tiles.retain_visible(content_mask.bounds);
        let paint = PathPaint {
            bounds: tiles.bounds(),
            content_mask,
            color,
            even_odd: path.even_odd().into(),
            pad: 0,
        };
        Self {
            order: 0,
            bounds: tiles.painted_bounds(),
            tiles: Rc::new(tiles),
            paint,
        }
    }

    pub fn tile_count(&self) -> usize {
        self.tiles.tiles().len()
    }

    pub fn append_to(
        &self,
        paints: &mut Vec<PathPaint>,
        curves: &mut Vec<PathCurve>,
        tiles: &mut Vec<PathTile>,
    ) {
        let paint_index = paints.len() as u32;
        let curve_start = curves.len() as u32;
        paints.push(self.paint);
        curves.extend_from_slice(self.tiles.curves());
        tiles.extend(self.tiles.tiles().iter().map(|tile| PathTile {
            paint: paint_index,
            curve_start: curve_start + tile.curve_start,
            ..*tile
        }));
    }
}

impl From<PaintedPath> for Primitive {
    fn from(path: PaintedPath) -> Self {
        Primitive::Path(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{point, size};

    fn square(x: f32) -> Bounds<ScaledPixels> {
        Bounds {
            origin: point(ScaledPixels(x), ScaledPixels(0.)),
            size: size(ScaledPixels(10.), ScaledPixels(10.)),
        }
    }

    fn quad(x: f32) -> Quad {
        Quad {
            bounds: square(x),
            content_mask: GpuContentMask::new(square(x)),
            ..Default::default()
        }
    }

    #[test]
    fn render_pass_boundaries_split_nested_layers_and_preserve_empty_passes() {
        let mut scene = Scene::default();
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.insert_primitive(quad(0.));
        scene.pop_layer();
        scene.insert_primitive(quad(100.));
        scene.pop_layer();
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.finish();

        let segments = scene.segments().collect::<Vec<_>>();
        assert_eq!(segments.len(), 5);
        assert_eq!(segments[0].boundary, None);
        assert!(
            segments[1..]
                .iter()
                .all(|segment| segment.boundary == Some(RenderPassBoundary::Backdrop))
        );
        assert_eq!(
            segments.iter().map(SceneSegment::quads).collect::<Vec<_>>(),
            [0..0, 0..1, 1..3, 3..3, 3..3]
        );
        assert_eq!(
            segments[1]
                .batches()
                .map(|batch| batch.label())
                .collect::<Vec<_>>(),
            ["quads (1)", "underlines (1)"]
        );
        assert_eq!(scene.quads[1].bounds, square(100.));
        assert_eq!(scene.quads[2].bounds, square(0.));
        assert_eq!(scene.batches().count(), 3);

        scene.clear();
        scene.insert_primitive(quad(0.));
        scene.finish();
        assert_eq!(scene.segments().len(), 1);
        assert_eq!(scene.segments().next().unwrap().quads(), 0..1);
    }

    fn begin_group(opacity: f32) -> RenderPassBoundary {
        RenderPassBoundary::BeginGroup { opacity }
    }

    fn group_states(scene: &Scene) -> Vec<(usize, f32, Range<usize>)> {
        scene
            .segments()
            .map(|segment| (segment.group_depth, segment.group_opacity, segment.quads()))
            .collect()
    }

    #[test]
    fn nested_opacity_groups_split_only_when_they_need_a_layer() {
        let mut scene = Scene::default();
        scene.insert_render_pass_boundary(begin_group(0.5));
        scene.insert_primitive(quad(0.));
        scene.insert_render_pass_boundary(begin_group(1.));
        scene.insert_render_pass_boundary(begin_group(0.25));
        scene.insert_primitive(quad(0.));
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.insert_primitive(quad(0.));
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        // Unmatched ends are ignored.
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.finish();

        assert_eq!(
            group_states(&scene),
            [
                (0, 1., 0..0),
                (1, 1., 0..1),
                (2, 1., 1..2),
                (1, 0.25, 2..3),
                (0, 0.5, 3..3),
            ]
        );
    }

    #[test]
    fn an_invisible_group_keeps_everything_in_it_out_of_the_scene() {
        let mut scene = Scene::default();
        scene.insert_render_pass_boundary(begin_group(0.));
        scene.insert_primitive(quad(0.));
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.insert_render_pass_boundary(begin_group(0.5));
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.pop_layer();
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.insert_primitive(quad(0.));
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.insert_primitive(quad(0.));
        scene.finish();

        assert_eq!(group_states(&scene), [(0, 1., 0..1)]);
    }

    #[test]
    fn finishing_a_scene_composites_open_groups() {
        let mut scene = Scene::default();
        scene.insert_render_pass_boundary(begin_group(0.5));
        scene.insert_primitive(quad(0.));
        scene.finish();

        assert_eq!(
            group_states(&scene),
            [(0, 1., 0..0), (1, 1., 0..1), (0, 0.5, 1..1)]
        );
    }

    #[test]
    fn target_plan_reuses_textures_across_groups_and_backdrops() {
        let targets = |target, source| SegmentTargets { target, source };
        let mut scene = Scene::default();
        assert_eq!(
            scene.plan_targets().segments.as_slice(),
            [targets(None, None)]
        );

        // Without a backdrop the window stays on the presentation target, and
        // sibling groups share one layer.
        for _ in 0..2 {
            scene.insert_render_pass_boundary(begin_group(0.5));
            scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        }
        let plan = scene.plan_targets();
        assert_eq!(plan.texture_count, 1);
        assert_eq!(
            plan.segments.as_slice(),
            [
                targets(None, None),
                targets(Some(0), None),
                targets(None, Some(0)),
                targets(Some(0), None),
                targets(None, Some(0)),
            ]
        );

        // A later backdrop needs the window's color in a texture until then.
        scene.clear();
        scene.insert_render_pass_boundary(begin_group(0.5));
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        let plan = scene.plan_targets();
        assert_eq!(plan.texture_count, 3);
        assert_eq!(
            plan.segments.as_slice(),
            [
                targets(Some(0), None),
                targets(Some(1), None),
                targets(Some(2), Some(1)),
                targets(Some(0), Some(2)),
                targets(None, Some(0)),
            ]
        );
    }

    #[test]
    fn segment_sorting_and_native_view_compaction_keep_absolute_indices() {
        let mut scene = Scene::default();
        let view = |id, hitbox_id| PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(id),
            hitbox_id,
            bounds: square(0.),
            content_mask: GpuContentMask::new(square(0.)),
            background: Hsla::default(),
        };
        let first = HitboxId::placeholder();
        scene.insert_primitive(view(1, first));
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(quad(20.));
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.insert_primitive(view(1, first.next()));
        scene.insert_render_pass_boundary(RenderPassBoundary::Backdrop);
        scene.insert_primitive(quad(40.));
        scene.insert_primitive(view(2, first.next().next()));
        scene.finish();

        // The overlapping quad moves behind the disjoint one within the first
        // segment. The final disjoint quad cannot sort back into that segment.
        assert_eq!(
            scene.quads.iter().map(|q| q.bounds).collect::<Vec<_>>(),
            [square(20.), square(0.), square(40.)]
        );
        let segments = scene.segments().collect::<Vec<_>>();
        assert_eq!(segments[1].batches().count(), 0);
        let mut last = segments[2].batches();
        assert!(matches!(last.next(), Some(PrimitiveBatch::Quads(range)) if range == (2..3)));
        assert!(matches!(last.next(), Some(PrimitiveBatch::NativeViews(range)) if range == (1..2)));
    }

    fn underline(x: f32) -> Underline {
        Underline {
            order: 0,
            wave_thickness: ScaledPixels(1.),
            bounds: square(x),
            content_mask: GpuContentMask::new(square(x)),
            color: Hsla::default(),
            thickness: ScaledPixels(1.),
            wavy: false.into(),
        }
    }

    #[test]
    fn nested_clips_keep_their_centers_and_rebase_on_replay() {
        use crate::px;

        let rounded = |x| {
            ContentMask::rounded(
                Bounds::new(point(px(x), px(0.)), size(px(10.), px(10.))),
                Corners::all(px(5.)),
            )
        };
        let mask = rounded(0.).intersect(&rounded(2.));
        assert!(!mask.contains(&point(px(2.1), px(1.))));
        assert!(!mask.contains(&point(px(9.9), px(1.))));
        assert!(mask.contains(&point(px(6.), px(1.))));
        let mut clips = Vec::new();
        let rect = ContentMask::new(mask.bounds);
        assert_eq!(rect.scale_into(2., &mut clips).clip_count, 0);
        assert!(clips.is_empty());
        let mut child = quad(0.);
        child.content_mask = mask.scale_into(2., &mut clips);
        let ops: [PaintOperation; 1] = [PaintOperation::Primitive(child.into())];
        let mut scene = Scene::default();
        scene.scale_content_mask(&rounded(20.), 2.);
        scene.replay_operations(&ops, &clips, &[], &mut |_, _| {});
        scene.finish();
        let replayed = scene.quads[0].content_mask;
        assert_eq!((replayed.clip_start, replayed.clip_count), (1, 2));
        assert_eq!(scene.rounded_clips[1].bounds.left(), ScaledPixels(0.));
        assert_eq!(scene.rounded_clips[2].bounds.left(), ScaledPixels(4.));
        assert_eq!(scene.rounded_clips[2].radii.top_left, ScaledPixels(10.));
        scene.clear();
        assert!(scene.rounded_clips.is_empty());
    }

    fn gradient(positions: &[f32]) -> MultiStopGradient {
        let stop = |position| crate::linear_color_stop(crate::red(), position);
        crate::multi_stop_linear_gradient(
            90.,
            Bounds::new(point(0., 0.), size(1., 1.)),
            [stop(0.), stop(0.1)],
            positions.iter().copied().map(stop),
        )
    }

    #[test]
    fn gradients_store_only_the_stops_beyond_the_second() {
        let mut scene = Scene::default();
        let two = scene.gradient_background(&gradient(&[]), 1.);
        assert_eq!(two.gradient_stops, 0);
        assert!(scene.gradient_stops.is_empty());

        let three = scene.gradient_background(&gradient(&[0.5]), 1.);
        let six = scene.gradient_background(&gradient(&[0.2, 0.4, 0.6, 0.8]), 0.5);
        assert_eq!((three.gradient_stops, six.gradient_stops), (1, 2));
        assert_eq!(
            scene
                .gradient_stops
                .iter()
                .map(|stop| (stop.position, stop.following, stop.color.a))
                .collect::<Vec<_>>(),
            [
                (0.5, 0., 1.),
                (0.2, 3., 0.5),
                (0.4, 2., 0.5),
                (0.6, 1., 0.5),
                (0.8, 0., 0.5),
            ]
        );

        // The same gradient again shares the stops.
        let again = scene.gradient_background(&gradient(&[0.2, 0.4, 0.6, 0.8]), 0.5);
        assert_eq!(again.gradient_stops, 2);
        assert_eq!(scene.gradient_stops.len(), 5);

        // Faded out entirely, it paints nothing and stores nothing.
        assert!(
            scene
                .gradient_background(&gradient(&[0.9]), 0.)
                .is_transparent()
        );
        assert_eq!(scene.gradient_stops.len(), 5);

        scene.clear();
        assert!(scene.gradient_stops.is_empty());
    }

    #[test]
    fn gradient_stops_rebase_on_replay() {
        let mut stops = Vec::new();
        let mut child = quad(0.);
        child.background = store_gradient(&mut stops, &gradient(&[0.5]), 1.);
        let operations: [PaintOperation; 1] = [PaintOperation::Primitive(child.into())];

        let mut scene = Scene::default();
        scene.gradient_background(&gradient(&[0.7, 0.8]), 1.);
        scene.replay_operations(&operations, &[], &stops, &mut |_, _| {});
        scene.finish();

        assert_eq!(scene.quads[0].background.gradient_stops, 3);
        assert_eq!(scene.gradient_stops[2].position, 0.5);
    }

    fn point_sprite(x: f32) -> PointSprite {
        PointSprite {
            center: point(ScaledPixels(x), ScaledPixels(5.)),
            radius: ScaledPixels(2.),
            color: crate::red(),
            shape: PointShape::Circle,
        }
    }

    fn painted_points(x: f32) -> PaintedPoints {
        PaintedPoints::new([point_sprite(x)], GpuContentMask::new(square(x - 5.)))
    }

    #[test]
    fn points_keep_paint_order_and_batch_consecutive_calls() {
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(painted_points(5.));
        scene.insert_primitive(painted_points(105.));
        scene.insert_primitive(quad(0.));
        assert_eq!(
            batch_labels(&mut scene),
            ["quads (1)", "point runs (2)", "quads (1)"]
        );
        let mut instances = Vec::new();
        for points in &scene.points {
            points.append_to(&mut instances);
        }
        assert_eq!(
            instances
                .iter()
                .map(|instance| instance.center.x.0)
                .collect::<Vec<_>>(),
            [5., 105.]
        );

        // Within a layer, points are drawn over underlines.
        scene.clear();
        scene.push_layer();
        scene.insert_primitive(painted_points(5.));
        scene.insert_primitive(underline(0.));
        scene.pop_layer();
        assert_eq!(
            batch_labels(&mut scene),
            ["underlines (1)", "point runs (1)"]
        );
    }

    #[test]
    fn points_that_cannot_paint_are_dropped() {
        let valid = point_sprite(5.25);
        let points = PaintedPoints::new(
            [
                PointSprite {
                    center: point(ScaledPixels(f32::NAN), ScaledPixels(0.)),
                    ..valid
                },
                PointSprite {
                    radius: ScaledPixels(0.),
                    ..valid
                },
                PointSprite {
                    radius: ScaledPixels(f32::INFINITY),
                    ..valid
                },
                PointSprite {
                    color: Hsla::default(),
                    ..valid
                },
                valid,
            ],
            GpuContentMask::new(square(0.)),
        );
        assert_eq!(points.sprites(), [valid]);
        // The shape and half a pixel of anti-aliasing on every side.
        assert_eq!(
            points.bounds,
            Bounds {
                origin: point(ScaledPixels(2.75), ScaledPixels(2.5)),
                size: size(ScaledPixels(5.), ScaledPixels(5.)),
            }
        );

        let mut scene = Scene::default();
        scene.insert_primitive(PaintedPoints::new([], GpuContentMask::new(square(0.))));
        // Entirely outside the content mask.
        scene.insert_primitive(PaintedPoints::new(
            [point_sprite(50.)],
            GpuContentMask::new(square(0.)),
        ));
        scene.finish();
        assert!(scene.points.is_empty());
    }

    #[test]
    fn points_follow_render_pass_boundaries_and_groups() {
        let mut scene = Scene::default();
        scene.insert_primitive(painted_points(5.));
        scene.insert_render_pass_boundary(begin_group(0.5));
        scene.insert_primitive(painted_points(5.));
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.insert_render_pass_boundary(begin_group(0.));
        scene.insert_primitive(painted_points(5.));
        scene.insert_render_pass_boundary(RenderPassBoundary::EndGroup);
        scene.finish();

        assert_eq!(scene.points.len(), 2);
        assert_eq!(
            scene
                .segments()
                .map(|segment| segment
                    .batches()
                    .map(|batch| batch.label())
                    .collect::<Vec<_>>())
                .collect::<Vec<_>>(),
            [
                vec!["point runs (1)".to_string()],
                vec!["point runs (1)".to_string()],
                vec![],
            ]
        );
    }

    #[test]
    fn replayed_points_share_sprites_and_rebase_their_clips() {
        use crate::px;

        let rounded = ContentMask::rounded(
            Bounds::new(point(px(0.), px(0.)), size(px(10.), px(10.))),
            Corners::all(px(5.)),
        );
        let mut clips = Vec::new();
        let mask = rounded.scale_into(1., &mut clips);
        let points = PaintedPoints::new([point_sprite(5.)], mask);
        let ops: [PaintOperation; 1] = [PaintOperation::Primitive(points.clone().into())];

        let mut scene = Scene::default();
        scene.scale_content_mask(&rounded, 2.);
        scene.replay_operations(&ops, &clips, &[], &mut |_, _| {});
        scene.finish();

        let replayed = &scene.points[0];
        assert_eq!(
            (
                replayed.content_mask.clip_start,
                replayed.content_mask.clip_count
            ),
            (1, 1)
        );
        assert!(Rc::ptr_eq(&replayed.sprites, &points.sprites));
    }

    #[test]
    fn counts_finished_instances_not_layer_commands_or_batches() {
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(quad(100.));
        scene.insert_primitive(underline(200.));
        scene.pop_layer();
        scene.finish();
        let counts = scene.primitive_counts();
        assert_eq!(counts.quads, 2);
        assert_eq!(counts.underlines, 1);
        assert_eq!(counts.total(), 3);
        scene.clear();
        assert_eq!(scene.primitive_counts().total(), 0);
    }

    fn batch_labels(scene: &mut Scene) -> Vec<String> {
        scene.finish();
        scene.batches().map(|batch| batch.label()).collect()
    }

    fn draw_orders(scene: &Scene) -> [Vec<DrawOrder>; 3] {
        [
            scene.quads.iter().map(|quad| quad.order).collect(),
            scene
                .underlines
                .iter()
                .map(|underline| underline.order)
                .collect(),
            scene.native_views.iter().map(|view| view.order).collect(),
        ]
    }

    #[test]
    fn a_native_view_in_a_layer_is_covered_by_what_the_layer_paints_after_it() {
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id: HitboxId::placeholder(),
            bounds: square(0.),
            content_mask: GpuContentMask::new(square(0.)),
            background: Hsla::default(),
        });
        scene.insert_primitive(quad(0.));
        // A quad beside the view shares nothing with it, so it isn't held back.
        scene.insert_primitive(quad(20.));
        scene.pop_layer();
        assert_eq!(
            batch_labels(&mut scene),
            ["quads (1)", "native views (1)", "quads (2)"]
        );
    }

    #[test]
    fn a_native_view_painted_twice_is_kept_where_it_was_painted_first() {
        let native_view = |hitbox_id: HitboxId, x: f32| PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id,
            bounds: square(x),
            content_mask: GpuContentMask::new(square(x)),
            background: Hsla::default(),
        };
        let first_hitbox = HitboxId::placeholder();
        let second_hitbox = first_hitbox.next();
        let mut scene = Scene::default();
        // The quad can't be drawn with the underline it covers, so the first
        // occurrence, painted over both, is drawn after the second, which
        // overlaps nothing.
        scene.insert_primitive(underline(0.));
        scene.insert_primitive(quad(0.));
        scene.insert_primitive(native_view(first_hitbox, 0.));
        scene.insert_primitive(native_view(second_hitbox, 20.));
        scene.finish();

        let shown = scene
            .native_views
            .iter()
            .map(|native_view| native_view.bounds)
            .collect::<Vec<_>>();
        assert_eq!(shown, [square(0.)]);
    }

    #[test]
    fn layers_are_drawn_in_paint_order() {
        // A quad painted after a layer goes above it.
        let mut scene = Scene::default();
        scene.insert_primitive(quad(0.));
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.insert_primitive(underline(5.));
        scene.pop_layer();
        scene.insert_primitive(quad(5.));
        assert_eq!(
            batch_labels(&mut scene),
            ["quads (1)", "underlines (2)", "quads (1)"]
        );

        // A layer goes above the layer painted before it.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.pop_layer();
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["underlines (1)", "quads (1)"]);
    }

    #[test]
    fn nested_layers_are_drawn_above_their_parents() {
        // A layer has one draw order, so what it paints after a nested layer
        // still goes below that layer.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        scene.insert_primitive(underline(5.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["underlines (2)", "quads (1)"]);

        // The same holds when the nested layer shares its parent's order.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.insert_primitive(quad(0.));
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        scene.insert_primitive(quad(8.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["quads (3)"]);
        assert_eq!(
            scene
                .quads
                .iter()
                .map(|quad| quad.bounds)
                .collect::<Vec<_>>(),
            [square(0.), square(8.), square(5.)]
        );

        // A layer goes above the layers nested in the layer before it.
        let mut scene = Scene::default();
        scene.push_layer();
        scene.push_layer();
        scene.insert_primitive(underline(0.));
        scene.pop_layer();
        scene.pop_layer();
        scene.push_layer();
        scene.insert_primitive(quad(5.));
        scene.pop_layer();
        assert_eq!(batch_labels(&mut scene), ["underlines (1)", "quads (1)"]);
    }

    #[test]
    fn replayed_layers_preserve_batching_across_frames() {
        let native_view = PaintNativeView {
            order: 0,
            id: NativeViewId::for_test(1),
            hitbox_id: HitboxId::placeholder(),
            bounds: square(0.),
            content_mask: GpuContentMask::new(square(0.)),
            background: Hsla::default(),
        };

        let mut direct = Scene::default();
        direct.insert_primitive(quad(0.));
        // Flat layer (fast path on replay).
        direct.push_layer();
        direct.insert_primitive(underline(0.));
        direct.insert_primitive(underline(5.));
        direct.pop_layer();
        // Empty layer.
        direct.push_layer();
        direct.pop_layer();
        // Nested layer (fallback path on replay).
        direct.push_layer();
        direct.insert_primitive(underline(0.));
        direct.push_layer();
        direct.insert_primitive(quad(5.));
        direct.pop_layer();
        direct.insert_primitive(underline(5.));
        direct.pop_layer();
        // Layer with a native view (fallback path on replay).
        direct.push_layer();
        direct.insert_primitive(quad(0.));
        direct.insert_primitive(native_view);
        direct.insert_primitive(quad(0.));
        direct.pop_layer();

        let mut operations: Vec<PaintOperation<()>> = Vec::new();
        let mut open_layers: Vec<OpenLayer> = Vec::new();
        let push_layer = |ops: &mut Vec<PaintOperation<()>>, layers: &mut Vec<OpenLayer>| {
            if let Some(outer) = layers.last_mut() {
                outer.invalidate();
            }
            layers.push(OpenLayer::new(ops.len()));
            ops.push(PaintOperation::StartLayer);
        };
        let push_primitive = |ops: &mut Vec<PaintOperation<()>>,
                              layers: &mut Vec<OpenLayer>,
                              primitive: Primitive| {
            let clipped = primitive.clipped_bounds();
            if let Some(layer) = layers.last_mut() {
                layer.record_primitive(&primitive, clipped);
            }
            ops.push(PaintOperation::Primitive(primitive));
        };
        let pop_layer = |ops: &mut Vec<PaintOperation<()>>, layers: &mut Vec<OpenLayer>| {
            if let Some(layer) = layers.pop() {
                layer.finish(ops);
            }
            ops.push(PaintOperation::EndLayer);
        };

        push_primitive(&mut operations, &mut open_layers, quad(0.).into());
        // Flat layer (collapsed into FlatLayer header).
        push_layer(&mut operations, &mut open_layers);
        push_primitive(&mut operations, &mut open_layers, underline(0.).into());
        push_primitive(&mut operations, &mut open_layers, underline(5.).into());
        pop_layer(&mut operations, &mut open_layers);
        assert!(matches!(operations[1], PaintOperation::FlatLayer(_)));
        // Empty layer (collapsed into empty FlatLayer header).
        push_layer(&mut operations, &mut open_layers);
        pop_layer(&mut operations, &mut open_layers);
        // Nested layer (stays StartLayer).
        push_layer(&mut operations, &mut open_layers);
        push_primitive(&mut operations, &mut open_layers, underline(0.).into());
        push_layer(&mut operations, &mut open_layers);
        push_primitive(&mut operations, &mut open_layers, quad(5.).into());
        pop_layer(&mut operations, &mut open_layers);
        push_primitive(&mut operations, &mut open_layers, underline(5.).into());
        pop_layer(&mut operations, &mut open_layers);
        // Layer with a native view (stays StartLayer).
        push_layer(&mut operations, &mut open_layers);
        push_primitive(&mut operations, &mut open_layers, quad(0.).into());
        push_primitive(&mut operations, &mut open_layers, native_view.into());
        push_primitive(&mut operations, &mut open_layers, quad(0.).into());
        pop_layer(&mut operations, &mut open_layers);

        let expected = batch_labels(&mut direct);

        // Replay twice in a row to verify repeated replays preserve batching.
        for _ in 0..2 {
            let mut replayed = Scene::default();
            replayed.replay_operations(&operations, &[], &[], &mut |_, _| {});
            assert_eq!(batch_labels(&mut replayed), expected);
            assert_eq!(draw_orders(&replayed), draw_orders(&direct));
        }

        // Replaying a flat layer inside an already-open layer falls back cleanly.
        let mut nested = Scene::default();
        nested.push_layer();
        nested.replay_operations(&operations, &[], &[], &mut |_, _| {});
        nested.pop_layer();
        nested.finish();
        assert_eq!(nested.quads.len(), direct.quads.len());
        assert_eq!(nested.underlines.len(), direct.underlines.len());
        assert_eq!(nested.native_views.len(), direct.native_views.len());
    }
}
