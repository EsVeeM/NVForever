//! The sky parts' shader (nvforever sky.wesl, with the night sky detail of night_sky.rs,
//! #2995): composed through Bevy's shader cache with Bevy's own imports and validated by
//! Naga for each alpha mode the sky parts use, with the definitions Bevy's mesh pipeline
//! sets for it (bevy_pbr render/mesh.rs `specialize`): none for the opaque dome and the
//! blended clouds and moon (`AlphaMode::Blend`), `PREMULTIPLY_ALPHA` with
//! `BLEND_PREMULTIPLIED_ALPHA` for the additive stars (`AlphaMode::Add`), each also with
//! `BINDLESS` (#7096: the sky material is bindless where the device allows it). No render
//! device is created; only a run of the game proves the pipeline.

mod support;
use support::{Compiled, Compiler};

/// The material's light (sky.rs `SkyDisplay::light`): the uniform at group 3, binding 100, or
/// with `BINDLESS` the array of them at binding 111.
fn sky_light_members(compiled: &Compiled, bindless: bool) -> (Vec<String>, u32) {
    let binding = if bindless { 111 } else { 100 };
    let (_, var) = compiled
        .module
        .global_variables
        .iter()
        .find(|(_, g)| g.binding.as_ref().is_some_and(|b| b.group == 3 && b.binding == binding))
        .unwrap_or_else(|| panic!("the SkyLight binding at group 3, binding {binding}"));
    let mut ty = var.ty;
    if let naga::TypeInner::Array { base, .. } = compiled.module.types[ty].inner {
        ty = base;
    }
    let naga::TypeInner::Struct { members, span } = &compiled.module.types[ty].inner else {
        panic!("SkyLight is a struct");
    };
    (members.iter().map(|m| m.name.clone().unwrap_or_default()).collect(), *span)
}

#[test]
fn the_sky_shader_compiles_with_the_night_sky_detail() {
    let mut compiler = Compiler::new(&[]);
    for extra in [
        &[][..],
        &["PREMULTIPLY_ALPHA", "BLEND_PREMULTIPLIED_ALPHA"][..],
        &["BINDLESS"][..],
        &["BINDLESS", "PREMULTIPLY_ALPHA", "BLEND_PREMULTIPLIED_ALPHA"][..],
    ] {
        let bindless = extra.contains(&"BINDLESS");
        let compiled = compiler.compile("nvforever/sky.wesl", extra);
        assert!(
            compiled.module.entry_points.iter().any(|e| e.stage == naga::ShaderStage::Fragment),
            "{extra:?}: a fragment entry point"
        );
        // sky.rs `SkyLight`: eleven vec4s in the Rust struct's order (ShaderType, std140).
        let (names, span) = sky_light_members(&compiled, bindless);
        assert_eq!(names, ["params", "glow", "sun_dir", "sun", "glare", "moon", "night", "disc", "twilight", "twilight_upper", "preset"], "{extra:?}");
        assert_eq!(span, 11 * 16, "{extra:?}");
        // #7096: bindless, the material group holds no sampler of its own (Bevy's shared sampler
        // arrays don't count against the 16 a stage may have on Metal); without it, two (102, 105).
        let samplers: Vec<u32> = compiled
            .module
            .global_variables
            .iter()
            .filter(|(_, g)| matches!(compiled.module.types[g.ty].inner, naga::TypeInner::Sampler { .. }))
            .filter_map(|(_, g)| g.binding.as_ref().filter(|b| b.group == 3).map(|b| b.binding))
            .collect();
        assert_eq!(samplers.iter().filter(|b| **b >= 100).copied().collect::<Vec<_>>(), if bindless { vec![] } else { vec![102, 105] }, "{extra:?}");
        // The twinkle's clock: the view's globals (group 0, binding 11).
        assert!(
            compiled
                .module
                .global_variables
                .iter()
                .any(|(_, g)| g.binding.as_ref().is_some_and(|b| b.group == 0 && b.binding == 11)),
            "{extra:?}: the globals uniform"
        );
        // The night sky detail's helpers, which both of the fragment's paths call (the Physical
        // branch too, #6478), are in the composed module (names may carry the composer's suffix).
        for helper in ["night_moon_part", "night_star_factor"] {
            assert!(
                compiled.module.functions.iter().any(|(_, f)| f.name.as_deref().is_some_and(|n| n.contains(helper))),
                "{extra:?}: {helper} is compiled"
            );
        }
    }
}
