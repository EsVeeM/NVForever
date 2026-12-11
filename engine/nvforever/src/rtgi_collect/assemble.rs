//! What the bounce light's solver takes ([`nvf_rtgi`]) of what a room was seen to draw in one frame
//! ([`Observed`]): the meshes read again by their NIF block or copied as they were, the textures'
//! levels that rays read, the materials, instances, lamps and rooms in one order that does not depend
//! on the order they were seen in, and the floor's seeds (docs/design/rtgi-collect.md "Putting it
//! together") [design]. Pure: the files come through [`Files`], and nothing is kept between calls.

use bevy::shape::Aabb3d;
use fnv_nav::NavMeshRecord;
use nvf_assets::model::geometry::MeshSource;
use nvf_assets::texture::levels::{Drawn, ImageSource, Lost};
use nvf_rtgi::{Cancel, Cone, Cull, Directional, Failed, Floor, FloorLimits, Instance, Lamp, Level, LightState, Material, Mesh, Room, SceneInput, Seeds, Texture, V3};
use std::collections::BTreeMap;
use std::time::Instant;

mod translucent;

/// What a room drew in one frame, as plain data; indices are into its own lists.
#[derive(Clone, Debug, Default)]
pub(crate) struct Observed {
    pub instances: Vec<Seen>,
    /// Emissive blended shapes. These never become ray geometry.
    pub emissive_blends: Vec<Seen>,
    pub meshes: Vec<MeshSeen>,
    /// Their textures are indices into `textures`.
    pub materials: Vec<Material>,
    pub textures: Vec<TextureSeen>,
    pub lamps: Vec<LampSeen>,
    pub directionals: Vec<Directional>,
    pub ambient: [f32; 3],
    pub rooms: Vec<Room>,
}

/// A drawn shape: its reference, mesh, material and place.
#[derive(Clone, Copy, Debug)]
pub(crate) struct Seen {
    pub reference: u32,
    pub mesh: usize,
    pub material: usize,
    pub world_from_local: [[f32; 4]; 3],
}

/// Where a drawn mesh's arrays are had from.
#[derive(Clone, Debug)]
pub(crate) enum MeshSeen {
    /// A shape of a model's file, read again by its block; its box as drawn.
    Block { source: MeshSource, drawn: Option<Aabb3d> },
    /// Arrays the main world still had in the frame (a morph, a private copy), copied then.
    Live(Mesh),
    /// Neither: a surface that cannot be had, which refuses the visit unless only actors draw it.
    Lost,
}

/// A drawn base colour or glow texture: its file as drawn, or why it is not had.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum TextureSeen {
    File(ImageSource, Drawn),
    Lost(String),
}

impl TextureSeen {
    fn path(&self) -> Option<&str> {
        match self {
            Self::File(source, _) => Some(&source.path),
            Self::Lost(_) => None,
        }
    }
}

/// A lamp that shines, in display values; a spot's direction (unit) and half angles (radians).
#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct LampSeen {
    pub position: [f32; 3],
    pub display: [f32; 3],
    pub range: f32,
    pub cone: Option<([f32; 3], f32, f32)>,
}

/// The files of the game as the assembly reads them.
pub(crate) trait Files {
    type File: AsRef<[u8]>;
    fn model_file(&self, path: &str, max_bytes: usize) -> Result<Self::File, String>;
    fn texture_file(&self, path: &str) -> Result<Self::File, Lost>;
    /// The arrays of these shapes of a model's file (block, name and the drawn mesh's box), in
    /// that order; an error for the file as a whole.
    fn meshes(&self, file: &Self::File, wanted: &[(u32, &str, Option<Aabb3d>)]) -> Result<Vec<Mesh>, String>;
    /// The levels of a texture that rays read (`texture::levels::read`).
    fn texture(&self, file: &Self::File, from: &ImageSource, drawn: &Drawn, tested: bool) -> Result<Texture, Lost>;
    /// Whether a placed reference's base is an actor or a creature.
    fn actor(&self, reference: u32) -> bool;
}

/// [design] The most of what is put together, each looked at before the work it bounds; the
/// capture has its own (capture.rs).
#[derive(Clone, Copy, Debug)]
pub(crate) struct Limits {
    /// Whole visit's give-up time, when the caller has one.
    pub deadline: Option<Instant>,
    pub instances: usize,
    pub files: usize,
    pub textures: usize,
    pub lamps: usize,
    pub rooms: usize,
    /// Of all the instances.
    pub triangles: usize,
    /// Arrays and texels.
    pub bytes: usize,
}

impl Default for Limits {
    fn default() -> Limits {
        Limits { deadline: None, instances: 20_000, files: 4096, textures: 4096, lamps: 4096, rooms: 1024, triangles: 1_000_000, bytes: 64 << 20 }
    }
}

/// Why there is no result: asked to stop, or a reason for the stock light.
#[derive(Clone, Debug, PartialEq)]
pub(crate) enum Stop {
    Cancelled,
    Refused(String),
}

fn refused<T>(why: impl Into<String>) -> Result<T, Stop> {
    Err(Stop::Refused(why.into()))
}

fn stop(f: Failed) -> Stop {
    match f {
        Failed::Cancelled => Stop::Cancelled,
        Failed::Unavailable(reason) => Stop::Refused(format!("the floor: {reason}")),
        other => Stop::Refused(format!("the floor: {other:?}")),
    }
}

/// What the putting together found, for the aid's line.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(crate) struct Tally {
    /// Instances left out as an actor's by their reference's record.
    pub actors: usize,
    pub files: usize,
    /// Meshes copied in the frame.
    pub live: usize,
    /// Opaque textures that are not had, as one texel: those without a decoder here (BC7, BC4,
    /// BC5; grey) and the rest (white).
    pub grey: usize,
    pub white: usize,
    pub triangles: usize,
    pub bytes: usize,
    pub emitters: usize,
    pub with_glow: usize,
    pub emitting_shapes: usize,
    pub translucent_sources: usize,
    pub translucent_samples: usize,
    pub translucent_dropped: usize,
    pub translucent_folded: usize,
    pub translucent_zero_area: usize,
    pub translucent_clamp_radius: f32,
    pub translucent_timed_out: bool,
}

impl Tally {
    fn translucent_line(&self) -> Option<String> {
        if self.translucent_timed_out {
            return Some(format!("rtgi translucent: sampler budget exhausted, 0 samples from 0 placed sources, {} shapes omitted; continuing room solve", self.translucent_dropped));
        }
        if self.translucent_samples == 0 && self.translucent_dropped == 0 {
            return None;
        }
        let mut line = format!("rtgi translucent: {} samples from {} placed sources, {} shapes omitted, {} zero-area samples omitted",
            self.translucent_samples, self.translucent_sources, self.translucent_dropped, self.translucent_zero_area);
        if self.translucent_folded > 0 {
            use std::fmt::Write;
            let _ = write!(line, ", {} octants folded; half-sphere cap can clip folded samples within {:.3} units", self.translucent_folded, self.translucent_clamp_radius);
        }
        Some(line)
    }
}

/// The solver's input for one visit (`nvf_rtgi::prepare`, `solve`, `fit`).
#[derive(Clone, Debug)]
pub(crate) struct Collected {
    pub scene: SceneInput,
    /// Alpha-weighted surface emission in the same world space as the captured shapes.
    pub emission_samples: Vec<nvf_rtgi::EmissionSample>,
    pub light: LightState,
    /// The lamps as seen, in the light's order: a cone's angles, which `Cone` keeps to itself.
    pub lamps: Vec<LampSeen>,
    /// The floor's triangles in the order they were read; `Floor::new` sorts its own.
    pub floor: Vec<[V3; 3]>,
    pub rooms: Vec<Room>,
    pub seeds: Seeds,
    pub tally: Tally,
}

/// The shapes wanted of one file by block: name and drawn box.
type Shapes<'a> = BTreeMap<u32, (&'a str, Option<Aabb3d>)>;

/// Whether two drawn boxes are the same, bit for bit (none is the same as none).
fn same_box(a: Option<Aabb3d>, b: Option<Aabb3d>) -> bool {
    let bits = |x: Option<Aabb3d>| x.map(|x| [x.min, x.max].map(|p| p.to_array().map(f32::to_bits)));
    bits(a) == bits(b)
}

/// A float as an integer of the same order as `total_cmp`.
fn bits(f: f32) -> u32 {
    let b = f.to_bits();
    if (b >> 31) == 1 {
        !b
    } else {
        b | (1 << 31)
    }
}

fn all_bits<'a>(fs: impl IntoIterator<Item = &'a f32>) -> Vec<u32> {
    fs.into_iter().map(|f| bits(*f)).collect()
}

/// A mesh's order among those not of a file: by its lengths, then its bits.
fn content(m: &Mesh) -> (Vec<usize>, Vec<u32>) {
    let lengths = vec![m.positions.len(), m.normals.len(), m.uv0.len(), m.colors.len(), m.indices.len()];
    let floats = m.positions.iter().flatten().chain(m.normals.iter().flatten()).chain(m.uv0.iter().flatten()).chain(m.colors.iter().flatten());
    (lengths, all_bits(floats).into_iter().chain(m.indices.iter().copied()).collect())
}

fn mesh_bytes(m: &Mesh) -> usize {
    12 * m.positions.len() + 12 * m.normals.len() + 8 * m.uv0.len() + 16 * m.colors.len() + 4 * m.indices.len()
}

fn texture_bytes(t: &Texture) -> usize {
    t.levels.iter().map(|l| 4 * l.texels.len()).sum()
}

/// One texel for an opaque texture that is not had.
fn texel(value: u8, srgb: bool, wrap: [nvf_rtgi::Wrap; 2]) -> Texture {
    Texture { levels: vec![Level { width: 1, height: 1, texels: vec![[value, value, value, 255]] }], srgb, wrap }
}

/// Every 256 items `cancel` is asked.
fn go_on(i: usize, cancel: Cancel) -> Result<(), Stop> {
    if i.is_multiple_of(256) && cancel() {
        return Err(Stop::Cancelled);
    }
    Ok(())
}

fn most(what: &str, n: usize, most: usize) -> Result<(), Stop> {
    if n > most {
        return refused(format!("{n} {what}, more than the {most} allowed"));
    }
    Ok(())
}

/// The first three of a list and how many there are.
fn named(items: &[String]) -> String {
    let first: Vec<&str> = items.iter().take(3).map(String::as_str).collect();
    format!("{} ({} in all)", first.join(", "), items.len())
}

/// The solver's input of what was seen, `floor` the navmesh's triangles of the cell ([`walked`]).
/// Actors are left out by their records first; then a surface that is not had, a file that is not,
/// a texture that is not had where a surface tests its alpha, and any limit refuse the visit.
/// `cancel` is asked before every file and texture and every 256 references or items.
pub(crate) fn assemble(seen: Observed, floor: Vec<[V3; 3]>, files: &impl Files, limits: &Limits, cancel: Cancel) -> Result<Collected, Stop> {
    let mut tally = Tally::default();
    most("instances", seen.instances.len(), limits.instances)?;
    most("lamps", seen.lamps.len() + seen.directionals.len(), limits.lamps)?;
    most("rooms", seen.rooms.len(), limits.rooms)?;

    // Actors by their records, each reference asked once.
    let mut actor = BTreeMap::new();
    for (i, s) in seen.instances.iter().enumerate() {
        go_on(i, cancel)?;
        actor.entry(s.reference).or_insert_with(|| files.actor(s.reference));
    }
    let kept: Vec<Seen> = seen.instances.iter().filter(|s| !actor[&s.reference]).copied().collect();
    tally.actors = seen.instances.len() - kept.len();
    let lost: Vec<String> = kept.iter().filter(|s| matches!(seen.meshes[s.mesh], MeshSeen::Lost)).map(|s| format!("{:#010x}", s.reference)).collect();
    if !lost.is_empty() {
        return refused(format!("surfaces with no file and no arrays: references {}", named(&lost)));
    }

    // Meshes: of files by path and block, one file open at a time; copied ones by content.
    let mut is_used = vec![false; seen.meshes.len()];
    for s in &kept {
        is_used[s.mesh] = true;
    }
    let used = |m: usize| is_used[m];
    let mut by_file: BTreeMap<&str, Shapes> = BTreeMap::new();
    for seen_mesh in seen.meshes.iter().enumerate().filter(|(m, _)| used(*m)).map(|(_, s)| s) {
        if let MeshSeen::Block { source, drawn } = seen_mesh {
            // Every mesh of one block must say the same of it, whichever was seen first.
            match by_file.entry(&source.path).or_default().entry(source.block) {
                std::collections::btree_map::Entry::Vacant(v) => {
                    v.insert((&source.name, *drawn));
                }
                std::collections::btree_map::Entry::Occupied(o) if o.get().0 == source.name && same_box(o.get().1, *drawn) => {}
                std::collections::btree_map::Entry::Occupied(_) => return refused(format!("{} block {}: two drawn meshes of it disagree on its name or box", source.path, source.block)),
            }
        }
    }
    most("model files", by_file.len(), limits.files)?;
    let mut read: BTreeMap<(&str, u32), Mesh> = BTreeMap::new();
    let mut shared = translucent::Shared::new(&seen);
    for (path, shapes) in &by_file {
        if cancel() {
            return Err(Stop::Cancelled);
        }
        let wanted: Vec<(u32, &str, Option<Aabb3d>)> = shapes.iter().map(|(block, (name, drawn))| (*block, *name, *drawn)).collect();
        let file = files.model_file(path, usize::MAX).map_err(|e| Stop::Refused(format!("{path}: {e}")))?;
        let arrays = files.meshes(&file, &wanted).map_err(|e| Stop::Refused(format!("{path}: {e}")))?;
        shared.keep(path, Some(file));
        if arrays.len() != wanted.len() {
            return refused(format!("{path}: {} shapes read for {}", arrays.len(), wanted.len()));
        }
        for ((block, ..), mesh) in wanted.iter().zip(arrays) {
            tally.bytes += mesh_bytes(&mesh);
            most("bytes of arrays and texels", tally.bytes, limits.bytes)?;
            read.insert((path, *block), mesh);
        }
    }
    tally.files = by_file.len();
    let mut live: BTreeMap<(Vec<usize>, Vec<u32>), &Mesh> = BTreeMap::new();
    for seen_mesh in seen.meshes.iter().enumerate().filter(|(m, _)| used(*m)).map(|(_, s)| s) {
        if let MeshSeen::Live(mesh) = seen_mesh {
            if live.insert(content(mesh), mesh).is_none() {
                tally.bytes += mesh_bytes(mesh);
            }
        }
    }
    tally.live = live.len();
    most("bytes of arrays and texels", tally.bytes, limits.bytes)?;
    // Numbered in that order: files' first, by path and block, then the copied ones by content.
    let file_number: BTreeMap<(&str, u32), usize> = read.keys().enumerate().map(|(n, k)| (*k, n)).collect();
    let live_number: BTreeMap<&(Vec<usize>, Vec<u32>), usize> = live.keys().enumerate().map(|(n, k)| (k, read.len() + n)).collect();
    let mesh_number = |m: usize| match &seen.meshes[m] {
        MeshSeen::Block { source, .. } => file_number[&(source.path.as_str(), source.block)],
        MeshSeen::Live(mesh) => live_number[&content(mesh)],
        MeshSeen::Lost => unreachable!("refused above"),
    };
    let numbers: Vec<Option<usize>> = (0..seen.meshes.len()).map(|m| used(m).then(|| mesh_number(m))).collect();
    let meshes: Vec<Mesh> = read.into_values().chain(live.into_values().cloned()).collect();

    // Textures: the levels read where any material that is drawn tests the alpha.
    let materials_used: Vec<usize> = {
        let mut m: Vec<usize> = kept.iter().map(|s| s.material).collect();
        m.sort_unstable();
        m.dedup();
        m
    };
    let mut tested = vec![false; seen.textures.len()];
    let mut wanted_textures = vec![false; seen.textures.len()];
    for m in &materials_used {
        if let Some(t) = seen.materials[*m].glow {
            wanted_textures[t] = true;
        }
        if let Some(t) = seen.materials[*m].texture {
            wanted_textures[t] = true;
            tested[t] |= seen.materials[*m].cutoff > 0.0;
        }
    }
    most("textures", wanted_textures.iter().filter(|w| **w).count(), limits.textures)?;
    let mut missing = vec![false; seen.textures.len()];
    let mut textures: BTreeMap<usize, (TextureKey, Texture)> = BTreeMap::new();
    let mut wanted: Vec<_> = seen.textures.iter().enumerate().filter(|(t, _)| wanted_textures[*t]).collect();
    if !seen.emissive_blends.is_empty() {
        wanted.sort_by_key(|(_, t)| t.path());
    }
    for views in wanted.chunk_by(|(_, a), (_, b)| a.path() == b.path()) {
        if cancel() {
            return Err(Stop::Cancelled);
        }
        let path = views[0].1.path();
        let file = path.map(|path| files.texture_file(path));
        for &(t, from) in views {
            if cancel() {
                return Err(Stop::Cancelled);
            }
            let (got, path, usage) = match from {
                TextureSeen::File(source, drawn) => {
                    let got = file.as_ref().expect("file view").as_ref().map_err(Clone::clone)
                        .and_then(|f| files.texture(f, source, drawn, tested[t]));
                    (got, source.path.as_str(), source.usage as u8)
                }
                TextureSeen::Lost(why) => (Err(Lost::Broken(why.clone())), "", 0),
            };
            let wrap = match from {
                TextureSeen::File(_, d) => d.wrap,
                TextureSeen::Lost(_) => [nvf_rtgi::Wrap::Repeat; 2],
            };
            let srgb = matches!(from, TextureSeen::File(_, d) if d.format.is_srgb());
            missing[t] = got.is_err();
            let texture = match got {
                Ok(texture) => texture,
                Err(why) if tested[t] => return refused(format!("texture {path}: {why:?}, and a surface tests its alpha")),
                Err(Lost::Undecoded(_)) => {
                    tally.grey += 1;
                    texel(128, srgb, wrap)
                }
                Err(_) => {
                    tally.white += 1;
                    texel(255, srgb, wrap)
                }
            };
            tally.bytes += texture_bytes(&texture);
            most("bytes of arrays and texels", tally.bytes, limits.bytes)?;
            let key = TextureKey::of(path, usage, &texture);
            textures.insert(t, (key, texture));
        }
        if let Some((path, file)) = path.zip(file) {
            shared.keep(path, file.ok());
        }
    }
    let mut keys: Vec<&TextureKey> = textures.values().map(|(k, _)| k).collect();
    keys.sort();
    keys.dedup();
    let texture_number = |t: usize| keys.binary_search(&&textures[&t].0).expect("a key of its own");
    let mut texture_list: Vec<Option<Texture>> = vec![None; keys.len()];
    for (t, (_, texture)) in &textures {
        texture_list[texture_number(*t)].get_or_insert_with(|| texture.clone());
    }

    // Materials, merged only when all of it is equal.
    let renumbered = |m: usize| {
        let mut m = seen.materials[m];
        // A white fallback in a glow slot would turn an unreadable screen into a luminous panel.
        if m.glow.is_some_and(|t| missing[t]) {
            m.emission = [0.0; 3];
            m.glow = None;
        }
        m.texture = m.texture.map(texture_number);
        m.glow = m.glow.map(texture_number);
        m
    };
    let mut material_keys: Vec<(MaterialKey, usize)> = materials_used.iter().map(|m| (MaterialKey::of(&renumbered(*m)), *m)).collect();
    material_keys.sort();
    material_keys.dedup_by(|a, b| a.0 == b.0);
    let material_number = |m: usize| material_keys.binary_search_by(|(k, _)| k.cmp(&MaterialKey::of(&renumbered(m)))).expect("a key of its own");
    let materials: Vec<Material> = material_keys.iter().map(|(_, m)| renumbered(*m)).collect();

    // Instances by reference, mesh, place and material; equal ones both stay.
    let mut instances: Vec<(u32, Instance)> = Vec::with_capacity(kept.len());
    for (n, s) in kept.iter().enumerate() {
        go_on(n, cancel)?;
        instances.push((s.reference, Instance { mesh: numbers[s.mesh].expect("used"), material: material_number(s.material), world_from_local: s.world_from_local }));
    }
    instances.sort_by_key(|(r, i)| (*r, i.mesh, all_bits(i.world_from_local.iter().flatten()), i.material));
    tally.emitters = materials.iter().filter(|m| m.emits()).count();
    tally.with_glow = materials.iter().filter(|m| m.emits() && m.glow.is_some()).count();
    tally.emitting_shapes = instances.iter().filter(|(_, i)| materials[i.material].emits()).count();
    tally.triangles = instances.iter().map(|(_, i)| meshes[i.mesh].indices.len() / 3).sum();
    most("triangles", tally.triangles, limits.triangles)?;

    // The light and the rooms, each by all that the solver sees of it.
    let (light, lamps) = light_of(seen.ambient, seen.lamps.clone(), seen.directionals.clone());
    let mut rooms = seen.rooms.clone();
    rooms.sort_by_key(|r| (all_bits(&r.center.0), all_bits(r.axes.iter().flat_map(|a| &a.0)), all_bits(&r.half)));

    let seeds = Seeds::of(Floor::new(&floor, &rooms, &FloorLimits::default(), cancel).map_err(stop)?);
    let scene = SceneInput { meshes, instances: instances.into_iter().map(|(_, i)| i).collect(), materials, textures: texture_list };
    let emission_samples = translucent::sample(&seen, files, shared, &mut tally, limits.deadline, cancel)?;
    if let Some(line) = tally.translucent_line() {
        bevy::log::info!("{line}");
    }
    Ok(Collected { scene, emission_samples, light, lamps, floor, rooms, seeds, tally })
}

/// The light as the solver takes it, in one order that does not depend on the order it was seen
/// in: the lamps and the directionals each by all that the solver sees of them, equal ones both
/// kept; and the lamps as seen in that order. The entry's light and the live updates' are made
/// here alike, so that the same lamps give the same light.
pub(crate) fn light_of(ambient: [f32; 3], mut lamps: Vec<LampSeen>, mut directionals: Vec<Directional>) -> (LightState, Vec<LampSeen>) {
    lamps.sort_by_key(|l| {
        let cone = l.cone.map(|(d, inner, outer)| (all_bits(&d), bits(inner), bits(outer)));
        (all_bits(&l.position), all_bits(&l.display), bits(l.range), cone)
    });
    let lit = lamps.iter().map(|l| Lamp { position: V3(l.position), display: V3(l.display), range: l.range, cone: l.cone.map(|(d, inner, outer)| Cone::new(V3(d), inner, outer)) }).collect();
    directionals.sort_by_key(|d| (all_bits(&d.to_source.0), all_bits(&d.display.0)));
    (LightState { ambient: V3(ambient), directionals, lamps: lit, source: nvf_rtgi::Source::Display }, lamps)
}

/// A texture's order: its file, usage, colour space, both wrap axes and its levels.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct TextureKey {
    path: String,
    usage: u8,
    srgb: bool,
    wrap: [u8; 2],
    levels: Vec<(usize, usize, Vec<[u8; 4]>)>,
}

impl TextureKey {
    fn of(path: &str, usage: u8, t: &Texture) -> TextureKey {
        let levels = t.levels.iter().map(|l| (l.width, l.height, l.texels.clone())).collect();
        TextureKey { path: path.into(), usage, srgb: t.srgb, wrap: t.wrap.map(|w| w as u8), levels }
    }
}

/// A material's order: its texture, its flags and all its numbers.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct MaterialKey {
    texture: Option<usize>,
    glow: Option<usize>,
    flags: [u8; 4],
    numbers: Vec<u32>,
}

impl MaterialKey {
    fn of(m: &Material) -> MaterialKey {
        let cull = match m.cull {
            Cull::None => 0,
            Cull::Back => 1,
            Cull::Front => 2,
        };
        let numbers = all_bits(m.base.iter().chain([&m.cutoff]).chain(m.uv.iter().flatten()).chain(&m.emission));
        MaterialKey { texture: m.texture, glow: m.glow, flags: [cull, m.double_sided.into(), m.unlit.into(), m.display_colors.into()], numbers }
    }
}

/// The triangles that can be walked on in `cell`, in Bevy's world space: of the winning navmeshes
/// (`fnv_nav::NavRecords`: the last definition of each FormID over the whole load order, deleted
/// winners left out) whose own DATA names the cell, wherever they are stored, but those initially
/// disabled, in FormID and record order as they are stored [documented: docs/spec-notes/navmesh.md
/// §2]. A triangle with a corner that is not there refuses the floor.
pub(crate) fn walked(navmeshes: &BTreeMap<u32, NavMeshRecord>, cell: u32) -> Result<Vec<[V3; 3]>, String> {
    let to_world = crate::world::game_to_bevy();
    let mut out = Vec::new();
    for n in navmeshes.values().filter(|n| n.cell == Some(cell) && !n.initially_disabled()) {
        for t in &n.triangles {
            let corner = |i: u16| n.vertices.get(usize::from(i)).map(|p| V3(to_world.transform_point(bevy::math::Vec3::from(*p)).to_array()));
            let [a, b, c] = t.v.map(corner);
            let (Some(a), Some(b), Some(c)) = (a, b, c) else { return Err(format!("a corner of navmesh {:#010x} is not there", n.form_id)) };
            out.push([a, b, c]);
        }
    }
    Ok(out)
}
