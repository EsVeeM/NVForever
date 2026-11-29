//! Source-over surfaces contribute to light through a bounded quadrature, separate from the
//! geometry that rays can hit. Material values and transforms are those captured in this frame.

use super::{
    Files, MeshSeen, Observed, Seen, Stop, Tally, TextureSeen, mesh_bytes, same_box, texture_bytes,
};
use bevy::math::{Mat3, Vec3};
use nvf_rtgi::{
    Cancel, Cull, EmissionSample, Lookup, MAX_EMISSION_SAMPLES, Material, Mesh, Sampler, V3,
};
use std::collections::BTreeMap;
use std::collections::btree_map::Entry;

const MAX_SHAPES: usize = 256;
const MAX_TRIANGLES: usize = 256 * 1024;
// Separate budgets count the decoded arrays/texels retained by the source pass, using the
// ordinary readers' per-file guards. Once hit, the rest may be omitted without refusing the scene.
const MAX_MESH_BYTES: usize = 12 << 20;
const MAX_TEXTURE_BYTES: usize = 8 << 20;
/// The integration candidates are finer than the final samples sent to the solver.
const STRATA_PER_SHAPE: usize = 32;
const SAMPLES_PER_SIMPLE_REF: usize = 8;

fn still(cancel: Cancel) -> Result<(), Stop> {
    if cancel() {
        Err(Stop::Cancelled)
    } else {
        Ok(())
    }
}

fn mesh_name(mesh: &MeshSeen) -> (&str, u32, &str) {
    match mesh {
        MeshSeen::Block { source, .. } => {
            (source.path.as_str(), source.block, source.name.as_str())
        }
        _ => ("", 0, ""),
    }
}

fn drawn_box_key(mesh: &MeshSeen) -> Option<[[u32; 3]; 2]> {
    let MeshSeen::Block {
        drawn: Some(bounds),
        ..
    } = mesh
    else {
        return None;
    };
    Some([
        bounds.min.to_array().map(f32::to_bits),
        bounds.max.to_array().map(f32::to_bits),
    ])
}

fn same_mesh(a: &MeshSeen, b: &MeshSeen) -> bool {
    match (a, b) {
        (
            MeshSeen::Block {
                source: a,
                drawn: box_a,
            },
            MeshSeen::Block {
                source: b,
                drawn: box_b,
            },
        ) => a.path == b.path && a.block == b.block && a.name == b.name && same_box(*box_a, *box_b),
        (MeshSeen::Live(a), MeshSeen::Live(b)) => {
            a.positions == b.positions
                && a.normals == b.normals
                && a.uv0 == b.uv0
                && a.colors == b.colors
                && a.indices == b.indices
        }
        _ => false,
    }
}

fn same_source(a: &Seen, b: &Seen, seen: &Observed) -> bool {
    let mut material_a = seen.materials[a.material];
    let mut material_b = seen.materials[b.material];
    let texture = |id: Option<usize>| id.and_then(|i| seen.textures.get(i));
    a.reference == b.reference
        && a.world_from_local == b.world_from_local
        && (a.mesh == b.mesh || same_mesh(&seen.meshes[a.mesh], &seen.meshes[b.mesh]))
        && texture(material_a.texture.take()) == texture(material_b.texture.take())
        && texture(material_a.glow.take()) == texture(material_b.glow.take())
        && material_a == material_b
}

/// Stable tie break for two live meshes at the same transform. File-backed meshes already have
/// stable keys independent of ECS traversal and asset handle allocation.
fn live_bits(mesh: &MeshSeen) -> u64 {
    let MeshSeen::Live(mesh) = mesh else { return 0 };
    mesh.positions
        .iter()
        .flatten()
        .chain(mesh.normals.iter().flatten())
        .chain(mesh.uv0.iter().flatten())
        .chain(mesh.colors.iter().flatten())
        .map(|v| v.to_bits())
        .chain(mesh.indices.iter().copied())
        .fold(0xcbf29ce484222325, |h, v| {
            (h ^ u64::from(v)).wrapping_mul(0x100000001b3)
        })
}

fn candidates(seen: &Observed) -> Vec<Seen> {
    let mut shapes: Vec<_> = seen
        .emissive_blends
        .iter()
        .copied()
        .filter(|s| {
            seen.meshes
                .get(s.mesh)
                .is_some_and(|m| !matches!(m, MeshSeen::Lost))
                && seen.materials.get(s.material).is_some()
        })
        .collect();
    let mut live_keys = BTreeMap::new();
    // Material identity includes the drawn format, alpha levels, usage and sampler, even when
    // two assets use the same path. Cache this tie-break once per selected texture.
    let mut texture_keys = BTreeMap::new();
    for s in &shapes {
        let m = &seen.materials[s.material];
        for id in m.texture.into_iter().chain(m.glow) {
            texture_keys
                .entry(id)
                .or_insert_with(|| format!("{:?}", seen.textures.get(id)));
        }
    }
    let texture_key = |id: Option<usize>| {
        id.and_then(|i| texture_keys.get(&i))
            .map_or("", String::as_str)
    };
    shapes.sort_by_cached_key(|s| {
        let mesh = &seen.meshes[s.mesh];
        let mat = &seen.materials[s.material];
        let bits = *live_keys.entry(s.mesh).or_insert_with(|| live_bits(mesh));
        (
            s.reference,
            mesh_name(mesh),
            drawn_box_key(mesh),
            bits,
            s.world_from_local.map(|r| r.map(f32::to_bits)),
            texture_key(mat.texture),
            texture_key(mat.glow),
            mat.base.map(f32::to_bits),
            mat.emission.map(f32::to_bits),
            mat.uv.map(|r| r.map(f32::to_bits)),
            (
                mat.cull as u8,
                mat.cutoff.to_bits(),
                mat.unlit,
                mat.double_sided,
                mat.display_colors,
            ),
        )
    });
    shapes.dedup_by(|a, b| same_source(a, b, seen));
    // Give each reference a first shape before taking more shapes from any one reference.
    let mut previous = None;
    let mut rank = 0;
    let mut ranked: Vec<_> = shapes
        .into_iter()
        .map(|shape| {
            rank = if previous == Some(shape.reference) {
                rank + 1
            } else {
                0
            };
            previous = Some(shape.reference);
            (rank, shape)
        })
        .collect();
    ranked.sort_by_key(|(rank, s)| (*rank, s.reference));
    ranked
        .into_iter()
        .take(MAX_SHAPES)
        .map(|(_, shape)| shape)
        .collect()
}

/// Read each selected NIF once. A bad or unavailable emissive source is omitted without changing
/// the normal scene's input. The separate byte limits include allocations from new file reads.
fn source_meshes<'a>(
    seen: &'a Observed,
    shapes: &[Seen],
    files: &impl Files,
    cancel: Cancel,
) -> Result<BTreeMap<(&'a str, u32), Mesh>, Stop> {
    let mut by_file = BTreeMap::<_, BTreeMap<_, _>>::new();
    for s in shapes {
        if let MeshSeen::Block { source, drawn } = &seen.meshes[s.mesh] {
            by_file
                .entry(source.path.as_str())
                .or_default()
                .entry(source.block)
                .or_insert((source.name.as_str(), *drawn));
        }
    }
    let mut bytes = 0usize;
    let mut meshes = BTreeMap::new();
    for (path, blocks) in by_file {
        still(cancel)?;
        if bytes >= MAX_MESH_BYTES {
            break;
        }
        let wanted: Vec<_> = blocks
            .into_iter()
            .map(|(block, (name, bounds))| (block, name, bounds))
            .collect();
        let Ok(arrays) = files.meshes(path, &wanted) else {
            continue;
        };
        if arrays.len() != wanted.len() {
            continue;
        }
        for ((block, ..), mesh) in wanted.into_iter().zip(arrays) {
            let size = mesh_bytes(&mesh);
            if bytes.saturating_add(size) <= MAX_MESH_BYTES {
                bytes += size;
                meshes.insert((path, block), mesh);
            }
        }
    }
    Ok(meshes)
}

fn source_textures(
    seen: &Observed,
    shapes: &[Seen],
    files: &impl Files,
    cancel: Cancel,
) -> Result<BTreeMap<usize, Option<Sampler>>, Stop> {
    let mut bytes = 0usize;
    let mut textures = BTreeMap::new();
    for s in shapes {
        let m = &seen.materials[s.material];
        for id in m.texture.into_iter().chain(m.glow) {
            let Entry::Vacant(entry) = textures.entry(id) else {
                continue;
            };
            still(cancel)?;
            let texture = if bytes < MAX_TEXTURE_BYTES {
                match seen.textures.get(id) {
                    // Read the alpha level as well as the colour level. Missing alpha or glow
                    // cannot safely stand in for a source that would then emit across its quad.
                    Some(TextureSeen::File(source, drawn)) => {
                        files.texture(source, drawn, true).ok()
                    }
                    _ => None,
                }
            } else {
                None
            };
            let sampler = texture.and_then(|t| {
                let size = texture_bytes(&t);
                if bytes.saturating_add(size) > MAX_TEXTURE_BYTES {
                    return None;
                }
                bytes += size;
                Sampler::new(t)
            });
            entry.insert(sampler);
        }
    }
    Ok(textures)
}

struct Surface<'a> {
    material: &'a Material,
    base: Option<&'a Sampler>,
    glow: Option<&'a Sampler>,
}

impl<'a> Surface<'a> {
    fn new(material: &'a Material, cache: &'a BTreeMap<usize, Option<Sampler>>) -> Option<Self> {
        let fetch = |i: Option<usize>| match i {
            Some(id) => cache.get(&id)?.as_ref().map(Some),
            None => Some(None),
        };
        if !material
            .base
            .iter()
            .chain(material.emission.iter())
            .all(|v| v.is_finite() && *v >= 0.0)
            || !material.uv.iter().flatten().all(|v| v.is_finite())
        {
            return None;
        }
        Some(Self {
            material,
            base: fetch(material.texture)?,
            glow: fetch(material.glow)?,
        })
    }

    /// Linear radiance of source-over emission, premultiplied by continuous coverage. Lit
    /// emission uses the authored glow map independently of the colour and tint of the substrate.
    /// Unlit emission uses the drawn base colour including any interpolated vertex tint.
    fn radiance(&self, uv: [f32; 2], tint: [f32; 4]) -> Option<[f32; 3]> {
        let m = self.material;
        let uv = m.uv.map(|[a, b, c]| a * uv[0] + b * uv[1] + c);
        if !uv.into_iter().chain(tint).all(|v| v.is_finite()) {
            return None;
        }
        let alpha = self
            .base
            .map_or(1.0, |base| base.sample(uv, Lookup::Alpha)[3]);
        let coverage = (alpha * tint[3] * m.base[3]).clamp(0.0, 1.0);
        if coverage <= 0.0 {
            return None;
        }
        let base = self.base.map_or([1.0; 4], |t| t.sample(uv, Lookup::Color));
        let glow = self.glow.map_or([1.0; 4], |t| t.sample(uv, Lookup::Color));
        let rgb = std::array::from_fn(|i| {
            let tint = if m.display_colors {
                display_to_linear(tint[i])
            } else {
                tint[i]
            };
            let colour = if m.unlit {
                m.base[i] * base[i] * tint
            } else {
                1.0
            };
            (colour * glow[i] * m.emission[i]).clamp(0.0, 1.0) * coverage
        });
        (rgb.iter().all(|v| v.is_finite()) && rgb.iter().any(|v| *v > 0.0)).then_some(rgb)
    }
}

fn display_to_linear(v: f32) -> f32 {
    let v = v.clamp(0.0, 1.0);
    if v <= 0.04045 {
        v / 12.92
    } else {
        ((v + 0.055) / 1.055).powf(2.4)
    }
}

/// A candidate point is the representative of one equal-area stratum of a transformed shape.
struct Triangle {
    corners: [usize; 3],
    normal: Vec3,
    area_end: f64,
}

fn interpolate<const N: usize>(
    values: &[[f32; N]],
    corners: [usize; 3],
    w: [f32; 3],
    default: [f32; N],
) -> [f32; N] {
    if values.is_empty() {
        return default;
    }
    std::array::from_fn(|k| (0..3).map(|i| w[i] * values[corners[i]][k]).sum())
}

fn shape_samples(
    mesh: &Mesh,
    source: &Seen,
    surface: &Surface<'_>,
    budget: &mut usize,
    cancel: Cancel,
) -> Result<Vec<EmissionSample>, Stop> {
    if !mesh.indices.len().is_multiple_of(3)
        || mesh.indices.len() / 3 > *budget
        || (!mesh.uv0.is_empty() && mesh.uv0.len() != mesh.positions.len())
        || (!mesh.colors.is_empty() && mesh.colors.len() != mesh.positions.len())
        || (mesh.uv0.is_empty() && (surface.base.is_some() || surface.glow.is_some()))
    {
        return Ok(Vec::new());
    }
    let [x, y, z] = source.world_from_local;
    let linear = Mat3::from_cols(
        Vec3::new(x[0], y[0], z[0]),
        Vec3::new(x[1], y[1], z[1]),
        Vec3::new(x[2], y[2], z[2]),
    );
    let translation = Vec3::new(x[3], y[3], z[3]);
    let det = linear.determinant();
    if !det.is_finite() || det == 0.0 || !translation.is_finite() {
        return Ok(Vec::new());
    }
    *budget -= mesh.indices.len() / 3;
    let points = &mesh.positions;
    // Mirrored instances keep their authored front, as they do in the ray scene.
    let facing = det.signum()
        * if surface.material.cull == Cull::Front {
            -1.0
        } else {
            1.0
        };
    let mut triangles = Vec::new();
    let mut area = 0.0;
    let (index_triples, _) = mesh.indices.as_chunks::<3>();
    for (n, triple) in index_triples.iter().enumerate() {
        if n.is_multiple_of(256) {
            still(cancel)?;
        }
        let [a, b, c] = triple.map(|index| index as usize);
        let (Some(a_pos), Some(b_pos), Some(c_pos)) = (points.get(a), points.get(b), points.get(c))
        else {
            continue;
        };
        let [a_pos, b_pos, c_pos] = [*a_pos, *b_pos, *c_pos].map(Vec3::from_array);
        let normal = (linear * (b_pos - a_pos)).cross(linear * (c_pos - a_pos));
        let length = normal.length();
        if !length.is_finite() || length <= 0.0 {
            continue;
        }
        area += f64::from(length) * 0.5;
        triangles.push(Triangle {
            corners: [a, b, c],
            normal: normal * (facing / length),
            area_end: area,
        });
    }
    if area <= 0.0 || area > 1e8 {
        return Ok(Vec::new());
    }
    let stride = area / STRATA_PER_SHAPE as f64;
    let weight = stride as f32;
    if weight <= 0.0 {
        return Ok(Vec::new());
    }
    let mut output = Vec::with_capacity(STRATA_PER_SHAPE);
    for i in 0..STRATA_PER_SHAPE {
        let bin = (i as f64 + 0.5) * stride;
        let Some(triangle) = triangles.get(triangles.partition_point(|t| t.area_end <= bin)) else {
            continue;
        };
        // Two decorrelated low-discrepancy dimensions on the selected triangle, with the
        // square-root transform from a uniform square to a uniform triangle.
        let u = ((i as f32 + 0.5) * 0.618_034).fract().sqrt();
        let v = ((i as f32 + 0.5) * 0.754_877_7).fract();
        let w = [1.0 - u, u * (1.0 - v), u * v];
        let uv = interpolate(&mesh.uv0, triangle.corners, w, [0.0; 2]);
        let tint = interpolate(&mesh.colors, triangle.corners, w, [1.0; 4]);
        let Some(radiance) = surface.radiance(uv, tint) else {
            continue;
        };
        let p = linear * Vec3::from_array(interpolate(points, triangle.corners, w, [0.0; 3]))
            + translation;
        if !p.is_finite() || p.abs().max_element() > 1e7 {
            continue;
        }
        output.push(EmissionSample {
            position: V3(p.to_array()),
            normal: V3(triangle.normal.to_array()),
            area: weight,
            radiance: V3(radiance),
            two_sided: surface.material.cull == Cull::None || surface.material.double_sided,
        });
    }
    Ok(output)
}

fn power(s: &EmissionSample) -> f64 {
    let [r, g, b] = s.radiance.0.map(f64::from);
    f64::from(s.area) * (0.2126 * r + 0.7152 * g + 0.0722 * b)
}

/// Collapse equal-flux strata to representative surface points while preserving integrated RGB
/// energy per stratum. Picking a real midpoint sample keeps its position, side and normal.
fn compact(samples: &[EmissionSample], count: usize, output: &mut Vec<EmissionSample>) {
    if samples.len() <= count {
        output.extend_from_slice(samples);
        return;
    }
    let total: f64 = samples.iter().map(power).sum();
    let stride = total / count as f64;
    let mut i = 0;
    let mut begin = 0.0;
    for n in 0..count {
        let lower = n as f64 * stride;
        let upper = (n + 1) as f64 * stride;
        let middle = (lower + upper) * 0.5;
        let mut representative = &samples[i];
        let mut area = 0.0;
        let mut rgb = [0.0; 3];
        while let Some(s) = samples.get(i) {
            let flux = power(s);
            let end = begin + flux;
            let interval = end.min(upper) - begin.max(lower);
            if interval > 0.0 {
                if begin <= middle && middle <= end {
                    representative = s;
                }
                let weight = f64::from(s.area) * interval / flux;
                area += weight;
                for (sum, color) in rgb.iter_mut().zip(s.radiance.0) {
                    *sum += weight * f64::from(color);
                }
            }
            if end >= upper || i + 1 == samples.len() {
                break;
            }
            i += 1;
            begin = end;
        }
        if area > 0.0 {
            output.push(EmissionSample {
                position: representative.position,
                normal: representative.normal,
                area: area as f32,
                radiance: V3(rgb.map(|v| (v / area) as f32)),
                two_sided: representative.two_sided,
            });
        }
    }
}

struct Group {
    rows: Vec<EmissionSample>,
    flux: f64,
}

struct ShapeRows<'a> {
    mesh: (&'a str, u32, &'a str),
    groups: Vec<Group>,
    rows: usize,
    flux: f64,
}

impl<'a> ShapeRows<'a> {
    fn new(samples: Vec<EmissionSample>, mesh: (&'a str, u32, &'a str)) -> Self {
        let rows = samples.len();
        let mut octants = [const { Vec::new() }; 8];
        for sample in samples {
            let [x, y, z] = sample.normal.0;
            let octant = usize::from(x < 0.0) + 2 * usize::from(y < 0.0) + 4 * usize::from(z < 0.0);
            octants[octant].push(sample);
        }
        let mut groups: Vec<_> = octants
            .into_iter()
            .filter(|rows| !rows.is_empty())
            .map(|rows| {
                let flux = rows.iter().map(power).sum();
                Group { rows, flux }
            })
            .collect();
        groups.sort_by(|a, b| b.flux.total_cmp(&a.flux));
        let flux = groups.iter().map(|group| group.flux).sum();
        Self {
            mesh,
            groups,
            rows,
            flux,
        }
    }
}

struct PlacedRows<'a> {
    id: u32,
    shapes: Vec<ShapeRows<'a>>,
    extra_orientations: Vec<f64>,
    flux: f64,
    rows: usize,
}

impl<'a> PlacedRows<'a> {
    fn new(id: u32, mut shapes: Vec<ShapeRows<'a>>) -> Self {
        shapes.sort_by(|a, b| b.flux.total_cmp(&a.flux));
        let mut extra_orientations: Vec<_> = shapes
            .iter()
            .flat_map(|s| s.groups.iter().skip(1))
            .map(|group| group.flux)
            .collect();
        extra_orientations.sort_by(|a, b| b.total_cmp(a));
        let flux = shapes.iter().map(|s| s.flux).sum();
        let rows = shapes.iter().map(|s| s.rows).sum();
        Self {
            id,
            shapes,
            extra_orientations,
            flux,
            rows,
        }
    }

    fn next(&self, assigned: usize) -> Option<(u8, f64)> {
        let complex = self.shapes.len() + self.extra_orientations.len() > SAMPLES_PER_SIMPLE_REF;
        if assigned >= self.rows || (!complex && assigned >= SAMPLES_PER_SIMPLE_REF) {
            return None;
        }
        if let Some(shape) = self.shapes.get(assigned) {
            return Some((2, shape.flux));
        }
        if let Some(&flux) = self.extra_orientations.get(assigned - self.shapes.len()) {
            return Some((1, flux));
        }
        Some((0, self.flux / (assigned as f64 + 1.0).powi(2)))
    }
}

fn allocate(placed: &[PlacedRows<'_>], limit: usize) -> Vec<usize> {
    let mut quotas = vec![1; placed.len()];
    // Each reference starts with one point. Then cover new shapes before orientations, and
    // orientations before refining. Higher flux wins ties within the same kind of contribution.
    for _ in placed.len()..limit {
        let chosen = placed
            .iter()
            .zip(&quotas)
            .enumerate()
            .filter_map(|(n, (source, &quota))| {
                source
                    .next(quota)
                    .map(|(kind, flux)| (n, kind, flux, source.id))
            })
            .max_by(|a, b| {
                a.1.cmp(&b.1)
                    .then_with(|| a.2.total_cmp(&b.2))
                    .then_with(|| b.3.cmp(&a.3))
            });
        let Some((n, ..)) = chosen else { break };
        quotas[n] += 1;
    }
    quotas
}

/// Every retained block gets an actual representative before a block receives a second one.
/// Then cover additional orientations by decreasing flux. Within one orientation bucket, all
/// normals face the same octant, so a representative cannot inherit an opposite face's energy.
fn emit_shapes(
    id: u32,
    shapes: &[ShapeRows<'_>],
    count: usize,
    output: &mut Vec<EmissionSample>,
) -> usize {
    let kept = shapes.len().min(count);
    let shapes = &shapes[..kept];
    let mut slots: Vec<(usize, &Group, usize)> = shapes
        .iter()
        .enumerate()
        .map(|(i, s)| (i, &s.groups[0], 1))
        .collect();
    let mut others: Vec<_> = shapes
        .iter()
        .enumerate()
        .flat_map(|(i, s)| s.groups[1..].iter().map(move |g| (i, g)))
        .collect();
    others.sort_by(|a, b| b.1.flux.total_cmp(&a.1.flux));
    slots.extend(
        others
            .into_iter()
            .take(count - kept)
            .map(|(i, group)| (i, group, 1)),
    );
    for _ in slots.len()..count {
        let slot = slots
            .iter_mut()
            .filter(|(_, g, n)| g.rows.len() > *n)
            .max_by(|a, b| (a.1.flux / a.2 as f64).total_cmp(&(b.1.flux / b.2 as f64)));
        let Some((_, _, assigned)) = slot else { break };
        *assigned += 1;
    }
    for (i, shape) in shapes.iter().enumerate() {
        let start = output.len();
        for &(_, group, assigned) in slots.iter().filter(|slot| slot.0 == i) {
            compact(&group.rows, assigned, output);
        }
        let (path, block, name) = shape.mesh;
        bevy::log::trace!(
            "rtgi translucent: placed source {id:08X}, block {block} {name:?} in {path:?}, {} samples, area {:.3}, flux {:.3}",
            output.len() - start,
            output[start..]
                .iter()
                .map(|s| f64::from(s.area))
                .sum::<f64>(),
            output[start..].iter().map(power).sum::<f64>(),
        );
    }
    kept
}

pub(super) fn sample(
    seen: &Observed,
    files: &impl Files,
    tally: &mut Tally,
    cancel: Cancel,
) -> Result<Vec<EmissionSample>, Stop> {
    if seen.emissive_blends.is_empty() {
        return Ok(Vec::new());
    }
    still(cancel)?;
    let mut actors = BTreeMap::new();
    let mut shapes = candidates(seen);
    shapes.retain(|s| {
        !*actors
            .entry(s.reference)
            .or_insert_with(|| files.actor(s.reference))
    });
    let meshes = source_meshes(seen, &shapes, files, cancel)?;
    let textures = source_textures(seen, &shapes, files, cancel)?;
    let mut remaining_triangles = MAX_TRIANGLES;
    let mut by_ref = BTreeMap::<u32, Vec<ShapeRows<'_>>>::new();
    for shape in shapes {
        still(cancel)?;
        let mesh = match &seen.meshes[shape.mesh] {
            MeshSeen::Live(mesh) => Some(mesh),
            MeshSeen::Block { source, .. } => meshes.get(&(source.path.as_str(), source.block)),
            MeshSeen::Lost => None,
        };
        let Some(mesh) = mesh else { continue };
        let Some(surface) = Surface::new(&seen.materials[shape.material], &textures) else {
            continue;
        };
        let samples = shape_samples(mesh, &shape, &surface, &mut remaining_triangles, cancel)?;
        if !samples.is_empty() {
            by_ref
                .entry(shape.reference)
                .or_default()
                .push(ShapeRows::new(samples, mesh_name(&seen.meshes[shape.mesh])));
        }
    }
    let mut ranked: Vec<_> = by_ref
        .into_iter()
        .map(|(id, shapes)| PlacedRows::new(id, shapes))
        .collect();
    ranked.sort_by(|a, b| b.flux.total_cmp(&a.flux).then_with(|| a.id.cmp(&b.id)));
    // With more contributing references than lanes, omit the faintest complete sources.
    // Energy stays at its placement and cannot move between rooms or unrelated objects.
    ranked.truncate(MAX_EMISSION_SAMPLES);
    tally.translucent_sources = ranked.len();
    let mut output = Vec::with_capacity(MAX_EMISSION_SAMPLES);
    let quota = allocate(&ranked, MAX_EMISSION_SAMPLES);
    let mut kept_shapes = 0;
    // Source attribution in paired captures. Keep the same allocation, animation observation
    // and ray scene in both arms, so neighboring sources retain exactly the same samples.
    let muted = crate::dev_aids::var("NVF_PLAY_DEBUG_RTGI_MUTE_TRANSLUCENT_REF").and_then(|s| {
        let hex = s.trim();
        u32::from_str_radix(hex.trim_start_matches("0x"), 16).ok()
    });
    for (PlacedRows { id, shapes, .. }, assigned) in ranked.into_iter().zip(quota) {
        let start = output.len();
        kept_shapes += emit_shapes(id, &shapes, assigned, &mut output);
        bevy::log::debug!(
            "rtgi translucent: placed source {id:08X}, {} samples, area {:.3}, flux {:.3}, RGB energy {:?}",
            output.len() - start,
            output[start..]
                .iter()
                .map(|s| f64::from(s.area))
                .sum::<f64>(),
            output[start..].iter().map(power).sum::<f64>(),
            std::array::from_fn::<_, 3, _>(|i| output[start..]
                .iter()
                .map(|s| f64::from(s.area) * f64::from(s.radiance.0[i]))
                .sum::<f64>()),
        );
        if muted == Some(id) {
            for s in &mut output[start..] {
                s.radiance = V3::ZERO;
            }
            bevy::log::info!("rtgi translucent: muted sampled light from placed source {id:08X}");
        }
    }
    tally.translucent_dropped = seen.emissive_blends.len() - kept_shapes;
    tally.translucent_samples = output.len();
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_representative_never_carries_an_opposite_normal_groups_energy() {
        let positive = EmissionSample {
            position: V3::ZERO,
            normal: V3([0.0, 1.0, 0.0]),
            area: 4.0,
            radiance: V3([1.0, 0.0, 0.0]),
            two_sided: false,
        };
        let negative = EmissionSample {
            normal: V3([0.0, -1.0, 0.0]),
            area: 1.0,
            radiance: V3([0.0, 0.0, 1.0]),
            ..positive
        };
        let shape = ShapeRows::new(vec![positive, negative], ("", 0, ""));
        let mut result = Vec::new();
        emit_shapes(5, &[shape], 1, &mut result);
        assert_eq!(result.len(), 1);
        assert_eq!(result[0].normal, positive.normal);
        assert_eq!(result[0].radiance, positive.radiance);
        assert_eq!(result[0].area, positive.area);
    }

    #[test]
    fn spare_lanes_represent_every_block_of_a_complex_fixture() {
        let make_shape = |block: u32| {
            let color = if block.is_multiple_of(2) {
                [0.2, 0.6, 0.0]
            } else {
                [1.0, 0.0, 0.0]
            };
            let point = EmissionSample {
                position: V3([block as f32, 0.0, 0.0]),
                normal: V3([0.0, 1.0, 0.0]),
                area: 1.0,
                radiance: V3(color),
                two_sided: false,
            };
            ShapeRows::new(vec![point; 32], ("gate.nif", block, "neon"))
        };
        let placed = [
            PlacedRows::new(1, (0..12).map(make_shape).collect()),
            PlacedRows::new(2, vec![make_shape(12)]),
        ];
        let quota = allocate(&placed, MAX_EMISSION_SAMPLES);
        assert_eq!(quota.iter().sum::<usize>(), MAX_EMISSION_SAMPLES);
        assert!((12..=63).contains(&quota[0]));
        assert!((1..=SAMPLES_PER_SIMPLE_REF).contains(&quota[1]));
        let mut result = Vec::new();
        assert_eq!(emit_shapes(1, &placed[0].shapes, quota[0], &mut result), 12);
        for block in 0u32..12 {
            let mut rows = result.iter().filter(|s| s.position.0[0] == block as f32);
            let total_area: f32 = rows.clone().map(|s| s.area).sum();
            assert!((total_area - 32.0).abs() < 1e-5);
            let expected = if block.is_multiple_of(2) {
                [0.2, 0.6, 0.0]
            } else {
                [1.0, 0.0, 0.0]
            };
            assert!(rows.all(|s| s.radiance.0 == expected));
        }
    }
}
