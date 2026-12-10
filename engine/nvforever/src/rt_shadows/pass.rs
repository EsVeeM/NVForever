//! The RT lamp shadows' visibility pass (rt_shadows.rs, slice S1b; docs/design/rt-shadows.md "S1b")
//! [design]: a compute pass of the world view after its depth prepass and before its main pass (where
//! the ambient occlusion's lighting pass is, ssao.rs), at half the main pass's resolution, one hard ray
//! a texel for each slotted lamp that reaches it. Its GPU objects and the pure parts of its uniform
//! here; render.rs schedules it. Made on the device itself, never through Bevy's cache (as the bounce
//! kernel's and the probe's).

use super::choose::K;
use bevy::math::{Mat4, UVec2, Vec3, Vec4};
#[cfg(test)]
use bevy::math::{IVec2, Vec2};

const SHADER: &str = include_str!("pass.wgsl");
/// The end gap: a ray to a lamp ends this many units short of it (at most half its length), so that
/// the lamp's own bulb or shade does not shadow it [design; small: a larger gap let light through
/// walls (plan R1.2.5)].
pub(crate) const END_GAP: u32 = 8;
/// The lift off the surface a unit of view distance (plus half a unit), against acne where the
/// captured triangles and the drawn depth differ [design].
pub(crate) const LIFT: f32 = 0.002;
/// Bytes of the pass's counts: rays, alpha candidates, housings' candidates (and a word to spare).
pub(crate) const COUNTS_BYTES: u64 = 16;
/// Bytes of the pass's uniform (`Pass` of pass.wgsl).
pub(crate) const PARAMS_BYTES: u64 = 64 + 16 * 5 + 16 * 2 * K as u64;
/// Formats of the visibility and the distances (both read unfiltered by the main pass).
pub(crate) const VISIBILITY_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rgba8Unorm;
pub(crate) const DISTANCE_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::R32Float;
pub(crate) const CONTACT_FORMAT: wgpu::TextureFormat = wgpu::TextureFormat::Rg32Float;

/// The half-resolution size of a main pass of `main`: each texel two pixels wide, rounded up.
pub(crate) fn half_size(main: UVec2) -> UVec2 {
    (main + UVec2::ONE) / 2
}

/// Contact's extra channel fits in 8 MiB, and nine rays per texel over the
/// 120-frame counter sample fit in u32. The cap applies to each target size.
pub(crate) fn half_contact_at(enabled: bool, size: UVec2) -> bool {
    enabled && u64::from(size.x) * u64::from(size.y) <= 1920 * 1080
}

/// Whether `half` is a main pass of `main` halved, each side rounded up (the line the smoke reads).
pub(crate) fn is_half(half: UVec2, main: UVec2) -> bool {
    (half * 2).cmpge(main).all() && (half * 2).cmple(main + UVec2::ONE).all() && half.cmpgt(UVec2::ZERO).all()
}

/// Texel i of the pass holds the main pass's pixel 2i (centre 2i + 0.5 from the viewport's
/// origin): a fragment at `rel` (its frame coordinates less the origin, pixel centres at .5) lies at
/// (rel - 0.5) / 2 in texels. The first of the four texels the upsample reads, and the fragment's
/// part between it and the next (rt_shadows.wesl `nvf_rt_visibility`, the same arithmetic).
#[cfg(test)]
pub(crate) fn texel_at(rel: Vec2) -> (IVec2, Vec2) {
    let at = (rel - Vec2::splat(0.5)) * 0.5;
    (at.floor().as_ivec2(), at - at.floor())
}

/// Of a texel's two neighbours along an axis, the one whose view distance is nearer its own (the
/// texel's surface across a silhouette): +1 or -1, 0 where neither holds a surface (pass.wgsl
/// `nearer`, the same rule).
#[cfg(test)]
pub(crate) fn nearer_neighbour(dist: f32, minus: Option<f32>, plus: Option<f32>) -> i32 {
    match (minus, plus) {
        (None, None) => 0,
        (None, Some(_)) => 1,
        (Some(_), None) => -1,
        (Some(m), Some(p)) => {
            if (p - dist).abs() < (m - dist).abs() {
                1
            } else {
                -1
            }
        }
    }
}

/// A slotted lamp as the pass takes it.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LampIn {
    pub(crate) at: Vec3,
    pub(crate) range: f32,
    /// A spot light's direction and outer half angle (radians).
    pub(crate) spot: Option<(Vec3, f32)>,
}

/// A slot's two words of the uniform: (position, reach; reach 0 for an empty slot), then (the spot's
/// direction, the cosine of its outer half angle; -2 for a point light).
pub(crate) fn lamp_words(lamp: Option<LampIn>) -> [Vec4; 2] {
    match lamp {
        None => [Vec4::ZERO, Vec4::new(0.0, 0.0, 0.0, -2.0)],
        Some(l) if !(l.range > 0.0 && l.range.is_finite() && l.at.is_finite()) => [Vec4::ZERO, Vec4::new(0.0, 0.0, 0.0, -2.0)],
        Some(l) => {
            let cone = match l.spot {
                Some((dir, outer)) if dir.length_squared() > 0.0 => dir.normalize().extend(outer.cos()),
                _ => Vec4::new(0.0, 0.0, 0.0, -2.0),
            };
            [l.at.extend(l.range), cone]
        }
    }
}

/// The view as the pass takes it: `clip_from_view` the prepass's own, jittered as Bevy jitters it
/// (render.rs `prepass_projection`), and the main pass's viewport origin in the depth texture.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct ViewIn {
    pub(crate) world_from_view: Mat4,
    pub(crate) clip_from_view: Mat4,
    pub(crate) origin: UVec2,
}

/// The room's counts the pass takes: the opaque geometry's triangles, and where the textures and the
/// vertex colours begin in its data (nvf_rtgi_live `RoomView::starts`); the shadow rays' instance mask
/// (effects.rs `SHADOW_MASK` in the effects' own structure, `ROOM_MASK` in the bounce light's).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct RoomIn {
    pub(crate) opaque: u32,
    pub(crate) textures_at: u32,
    pub(crate) colors_at: u32,
    pub(crate) mask: u32,
}

/// The pass's uniform, as pass.wgsl `Pass` lays it out, in 32-bit words.
pub(crate) fn params_words(view: ViewIn, half: UVec2, main: UVec2, room: RoomIn, lamps: &[Option<LampIn>; K]) -> Vec<u32> {
    let world_from_clip = view.world_from_view * view.clip_from_view.inverse();
    let view_from_world = view.world_from_view.inverse();
    let row_z = Vec4::new(view_from_world.x_axis.z, view_from_world.y_axis.z, view_from_world.z_axis.z, view_from_world.w_axis.z);
    let eye = view.world_from_view.w_axis.truncate();
    let mut f: Vec<f32> = world_from_clip.to_cols_array().to_vec();
    f.extend(row_z.to_array());
    f.extend(eye.extend(LIFT).to_array());
    let mut words: Vec<u32> = f.iter().map(|x| x.to_bits()).collect();
    words.extend([half.x, half.y, main.x, main.y]);
    words.extend([view.origin.x, view.origin.y, room.mask, 0]);
    words.extend([room.opaque, room.textures_at, room.colors_at, END_GAP]);
    for lamp in lamps {
        for w in lamp_words(*lamp) {
            words.extend(w.to_array().map(f32::to_bits));
        }
    }
    words
}

/// The pass's pipeline and group layout of one kind of prepass depth (single or multisampled).
pub(crate) struct PassPipeline {
    pub(crate) layout: wgpu::BindGroupLayout,
    pub(crate) pipeline: wgpu::ComputePipeline,
}

/// The shader's text for a kind of depth.
pub(crate) fn shader_text(multisampled: bool) -> String {
    SHADER.replace("DEPTH_TEXTURE", if multisampled { "texture_depth_multisampled_2d" } else { "texture_depth_2d" })
}

/// The optional kernel adds contact in depth G and uses the spare fourth counter.
pub(crate) fn half_shader_text(multisampled: bool) -> String {
    shader_text(multisampled)
        .replace("// HALF_CONTACT_FUNCTIONS", include_str!("half_contact.wgsl"))
        .replace("// HALF: ", "")
        .replace("texture_storage_2d<r32float", "texture_storage_2d<rg32float")
        .replace("array<atomic<u32>, 3>", "array<atomic<u32>, 4>")
        .replace("vec4<f32>(dist, 0.0, 0.0, 0.0)", "vec4<f32>(dist, contact, 0.0, 0.0)")
}

/// The stub kernel of the pass's aid (rt_shadows.rs `PASS_AID=stub`) [design]: no ray query, no
/// structure, nothing but the two textures in the pass's formats, written lit and with no distance
/// (the main pass then finds no agreeing texel: fully lit). The pipeline's layout keeps every
/// binding of the real pass (a layout may hold bindings a shader does not use).
const STUB: &str = "// The RT shadows' pass's stub kernel (rt_shadows/pass.rs, a test aid's): no ray query.
@group(0) @binding(6) var visibility: texture_storage_2d<rgba8unorm, write>;
@group(0) @binding(7) var distances: texture_storage_2d<r32float, write>;

@compute @workgroup_size(8, 8)
fn visibility_pass(@builtin(global_invocation_id) id: vec3<u32>) {
    let size = textureDimensions(visibility);
    if id.x < size.x && id.y < size.y {
        textureStore(visibility, vec2<i32>(id.xy), vec4<f32>(1.0));
        textureStore(distances, vec2<i32>(id.xy), vec4<f32>(0.0));
    }
}
";

/// The line the lamp loop of pass.wgsl begins with, and the line its texel's visibility is written
/// by (the inline kernel replaces what lies between them but the `if d > 0.0` block's close).
const LOOP_START: &str = "for (var k = 0u; k < K; k = k + 1u) {";
const VISIBILITY_STORE: &str = "textureStore(visibility, vec2<i32>(id.xy), vis);";

/// The inline kernel's lamp part (rt_shadows.rs `PASS_AID=inline`) [design]: one ray to slot 0's lamp,
/// its query declared here in the entry point, every candidate taken as solid (as the probe takes
/// them), the other slots lit.
const INLINE_LAMP: &str = "            // The pass's aid (inline): one ray to slot 0's lamp, every candidate solid.
            let lamp = params.lamps[0];
            let to = lamp.xyz - origin;
            let len = length(to);
            if lamp.w > 0.0 && len < lamp.w && len >= 1e-3 {
                var rq: ray_query;
                rayQueryInitialize(&rq, scene, RayDesc(RAY_FLAG_TERMINATE_ON_FIRST_HIT, 0xffu, 0.0, max(len - f32(params.room.w), 0.0), origin, to / len));
                rays += 1u;
                while rayQueryProceed(&rq) {
                    rayQueryConfirmIntersection(&rq);
                }
                if rayQueryGetCommittedIntersection(&rq).kind != RAY_QUERY_INTERSECTION_NONE {
                    vis.x = 0.0;
                }
            }
";

/// The start of the line holding byte `at` of `text`.
fn line_start(text: &str, at: usize) -> usize {
    text[..at].rfind('\n').map_or(0, |i| i + 1)
}

/// The inline kernel's text for a kind of depth: the direct kernel with its lamp loop replaced by
/// [`INLINE_LAMP`] (none where pass.wgsl no longer has the loop's lines: the real kernel's text, which
/// tests.rs rules out).
pub(crate) fn inline_shader_text(multisampled: bool) -> String {
    let text = shader_text(multisampled);
    let (Some(a), Some(b)) = (text.find(LOOP_START), text.find(VISIBILITY_STORE)) else { return text };
    // From the loop's line to the `if d > 0.0` block's closing line, which stays.
    let (from, to) = (line_start(&text, a), line_start(&text, line_start(&text, b).saturating_sub(1)));
    if from >= to {
        return text;
    }
    format!("{}{INLINE_LAMP}{}", &text[..from], &text[to..])
}

/// The lamp ray's first line of its candidate loop, and its line after that loop (pass.wgsl).
const CANDIDATES_START: &str = "while rayQueryProceed(&rq) {";
const COMMITTED: &str = "if rayQueryGetCommittedIntersection(&rq).kind != RAY_QUERY_INTERSECTION_NONE {";
/// The lamp ray's cull mask and its flag (pass.wgsl).
const SLOT_MASK: &str = "params.origin.z | (MASK_SLOT << k)";
const TERMINATE: &str = "RayDesc(RAY_FLAG_TERMINATE_ON_FIRST_HIT, params.origin.z";

/// The pass's aid's candidate loops (rt_shadows.rs `PassAid`) [design]: every candidate confirmed,
/// none read (`nocandidates`, `loopinline`: the probe's and `inline`'s loop).
const CONFIRM_ALL: &str = "                while rayQueryProceed(&rq) {
                    rayQueryConfirmIntersection(&rq);
                }
";
/// Each candidate read, only its kind looked at (`candidatekind`).
const KIND_ONLY: &str = "                while rayQueryProceed(&rq) {
                    let c = rayQueryGetCandidateIntersection(&rq);
                    if c.kind == RAY_QUERY_INTERSECTION_TRIANGLE {
                        rayQueryConfirmIntersection(&rq);
                    }
                }
";
/// Each candidate's fields the real loop reads, read and kept in the alpha candidates' count, every
/// triangle confirmed, no table read (`candidatefields`).
const FIELDS: &str = "                while rayQueryProceed(&rq) {
                    let c = rayQueryGetCandidateIntersection(&rq);
                    if c.kind == RAY_QUERY_INTERSECTION_TRIANGLE {
                        candidates += (c.instance_custom_data ^ c.geometry_index ^ c.primitive_index ^ bitcast<u32>(c.barycentrics.x + c.barycentrics.y)) & 1u;
                        rayQueryConfirmIntersection(&rq);
                    }
                }
";
/// `oneslot`'s lamp part before the real candidate loop: slot 0's body, its `continue`s one condition.
const ONE_SLOT_HEAD: &str = "            // The pass's aid (oneslot): the lamp loop's body for slot 0 alone, no loop, no continue.
            let k = 0u;
            let lamp = params.lamps[0];
            let cone = params.lamps[1];
            let to = lamp.xyz - origin;
            let len = length(to);
            let dir = to / max(len, 1e-3);
            if lamp.w > 0.0 && len < lamp.w && len >= 1e-3 && !(ok && dot(n, dir) < -0.25) && !(cone.w > -1.5 && dot(-dir, cone.xyz) < cone.w) {
                let end = max(len - min(f32(params.room.w), 0.5 * len), 0.0);
                var rq: ray_query;
                rayQueryInitialize(&rq, scene, RayDesc(RAY_FLAG_TERMINATE_ON_FIRST_HIT, params.origin.z | (MASK_SLOT << k), 0.0, end, origin, dir));
                rays += 1u;
";
/// ... and after it.
const ONE_SLOT_TAIL: &str = "                if rayQueryGetCommittedIntersection(&rq).kind != RAY_QUERY_INTERSECTION_NONE {
                    vis.x = 0.0;
                }
            }
";

/// The lamp ray's candidate loop in `text`: from its first line to the line after it.
fn candidate_loop(text: &str) -> Option<(usize, usize)> {
    let (a, b) = (text.find(CANDIDATES_START)?, text.find(COMMITTED)?);
    let (from, to) = (line_start(text, a), line_start(text, b));
    (from < to).then_some((from, to))
}

/// `text` with the lamp ray's candidate loop replaced by `body` (unchanged without it: tests.rs).
fn with_candidates(text: &str, body: &str) -> String {
    candidate_loop(text).map_or_else(|| text.to_string(), |(from, to)| format!("{}{body}{}", &text[..from], &text[to..]))
}

/// `text` with the lamp loop replaced by its body for slot 0 alone, the real candidate loop kept
/// (unchanged without them: tests.rs).
fn one_slot(text: &str) -> String {
    let (Some((cf, ct)), Some(a), Some(b)) = (candidate_loop(text), text.find(LOOP_START), text.find(VISIBILITY_STORE)) else { return text.to_string() };
    let (from, to) = (line_start(text, a), line_start(text, line_start(text, b).saturating_sub(1)));
    if from >= to {
        return text.to_string();
    }
    format!("{}{ONE_SLOT_HEAD}{}{ONE_SLOT_TAIL}{}", &text[..from], &text[cf..ct], &text[to..])
}

/// The kernel's text for a kind of depth, a contact target or not, and the pass's aid: the real
/// kernel's ([`shader_text`], [`half_shader_text`]) but for the stub and the inline kernels, whose
/// distances take the contact target's format where it is (the contact itself left out), and the
/// aids that take one thing from the real kernel (its contact kept).
pub(crate) fn kernel_text(multisampled: bool, half_contact: bool, aid: super::PassAid) -> String {
    use super::PassAid;
    let format = |t: String| if half_contact { t.replace("texture_storage_2d<r32float", "texture_storage_2d<rg32float") } else { t };
    let real = || if half_contact { half_shader_text(multisampled) } else { shader_text(multisampled) };
    match aid {
        PassAid::Stub => format(STUB.to_string()),
        PassAid::Inline => format(inline_shader_text(multisampled)),
        PassAid::OneSlot => one_slot(&real()),
        PassAid::NoMask => real().replace(SLOT_MASK, "0xffu"),
        PassAid::NoCandidates => with_candidates(&real(), CONFIRM_ALL),
        PassAid::CandidateKind => with_candidates(&real(), KIND_ONLY),
        PassAid::CandidateFields => with_candidates(&real(), FIELDS),
        PassAid::NoTerminate => real().replace(TERMINATE, "RayDesc(RAY_FLAG_NONE, params.origin.z"),
        PassAid::LoopInline => with_candidates(&real().replace(SLOT_MASK, "0xffu"), CONFIRM_ALL),
        _ => real(),
    }
}

impl PassPipeline {
    pub(crate) fn new(device: &wgpu::Device, multisampled: bool, half_contact: bool, aid: super::PassAid) -> Result<PassPipeline, String> {
        let entry = |binding, ty| wgpu::BindGroupLayoutEntry { binding, visibility: wgpu::ShaderStages::COMPUTE, ty, count: None };
        let read = wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only: true }, has_dynamic_offset: false, min_binding_size: None };
        let storage = |format| wgpu::BindingType::StorageTexture { access: wgpu::StorageTextureAccess::WriteOnly, format, view_dimension: wgpu::TextureViewDimension::D2 };
        let entries = [
            entry(0, wgpu::BindingType::AccelerationStructure { vertex_return: false }),
            entry(1, read),
            entry(2, read),
            entry(3, read),
            entry(4, wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Uniform, has_dynamic_offset: false, min_binding_size: wgpu::BufferSize::new(PARAMS_BYTES) }),
            entry(5, wgpu::BindingType::Texture { sample_type: wgpu::TextureSampleType::Depth, view_dimension: wgpu::TextureViewDimension::D2, multisampled }),
            entry(6, storage(VISIBILITY_FORMAT)),
            entry(7, storage(if half_contact { CONTACT_FORMAT } else { DISTANCE_FORMAT })),
            entry(8, wgpu::BindingType::Buffer { ty: wgpu::BufferBindingType::Storage { read_only: false }, has_dynamic_offset: false, min_binding_size: wgpu::BufferSize::new(COUNTS_BYTES) }),
            entry(9, read),
            entry(10, read),
        ];
        let text = kernel_text(multisampled, half_contact, aid);
        nvf_rtgi_live::scoped(device, "the RT shadows' pass", || {
            let described = wgpu::ShaderModuleDescriptor { label: Some("rt_shadows_pass"), source: wgpu::ShaderSource::Wgsl(text.into()) };
            let module = if aid == super::PassAid::Untracked {
                let checks = wgpu::ShaderRuntimeChecks { ray_query_initialization_tracking: false, ..wgpu::ShaderRuntimeChecks::checked() };
                // SAFETY: the pass's aid `untracked` alone. The kernel keeps the rules the tracking
                // checks: each query initialized before it proceeds, a candidate read and confirmed only
                // while it proceeds and only a triangle's, the committed hit read after it ends; its
                // ray's direction divided by a length of at least 1e-3 (bounds checks stay on).
                unsafe { device.create_shader_module_trusted(described, checks) }
            } else {
                device.create_shader_module(described)
            };
            let layout = device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor { label: Some("rt_shadows_pass"), entries: &entries });
            let whole = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor { label: Some("rt_shadows_pass"), bind_group_layouts: &[Some(&layout)], immediate_size: 0 });
            let pipeline = device.create_compute_pipeline(&wgpu::ComputePipelineDescriptor { label: Some("rt_shadows_pass"), layout: Some(&whole), module: &module, entry_point: Some("visibility_pass"), compilation_options: Default::default(), cache: None });
            PassPipeline { layout, pipeline }
        })
    }
}

/// The pass's two textures at a size, with the views the main pass binds (60, 61).
pub(crate) struct Targets {
    pub(crate) size: UVec2,
    pub(crate) half_contact: bool,
    pub(crate) visibility: bevy::render::render_resource::Texture,
    pub(crate) visibility_view: bevy::render::render_resource::TextureView,
    /// Held with its view (the view alone is bound).
    pub(crate) _distances: bevy::render::render_resource::Texture,
    pub(crate) distances_view: bevy::render::render_resource::TextureView,
}

impl Targets {
    /// `storage`: the pass writes them (else the 1x1 stand-ins of the arms that trace nothing,
    /// written once: lit, no distance).
    pub(crate) fn new(device: &bevy::render::renderer::RenderDevice, size: UVec2, storage: bool, half_contact: bool) -> Targets {
        let usage = if storage {
            wgpu::TextureUsages::STORAGE_BINDING | wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::RENDER_ATTACHMENT
        } else {
            wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST
        };
        let make = |label, format| {
            device.create_texture(&wgpu::TextureDescriptor {
                label: Some(label),
                size: wgpu::Extent3d { width: size.x.max(1), height: size.y.max(1), depth_or_array_layers: 1 },
                mip_level_count: 1,
                sample_count: 1,
                dimension: wgpu::TextureDimension::D2,
                format,
                usage,
                view_formats: &[],
            })
        };
        let visibility = make("rt_shadows_visibility", VISIBILITY_FORMAT);
        let distances = make("rt_shadows_distances", if half_contact { CONTACT_FORMAT } else { DISTANCE_FORMAT });
        let visibility_view = visibility.create_view(&wgpu::TextureViewDescriptor::default());
        let distances_view = distances.create_view(&wgpu::TextureViewDescriptor::default());
        Targets { size, half_contact, visibility, visibility_view, _distances: distances, distances_view }
    }
}
