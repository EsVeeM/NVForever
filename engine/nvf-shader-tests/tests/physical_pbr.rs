//! Physical PBR lighting (the Physical lighting row): `pbr_lighting.wesl` with OpenPBR
//! `Fd_OrenNayar` EON diffuse, reciprocal dielectric coupling, desktop 0.045 roughness
//! floor, physical inverse-square attenuation, `pbr_functions.wesl` with procedural
//! `ENVIRONMENT_MAP` IBL and Frostbite specular AO, and `fog.wesl` with linear
//! Beer-Lambert extinction/inscattering, validated by Naga across all world shaders.

mod support;
use support::{Compiled, Compiler};

/// Whether the composed module declares group 0, binding `binding`.
fn binds(compiled: &Compiled, binding: u32) -> bool {
    compiled
        .module
        .global_variables
        .iter()
        .any(|(_, g)| g.binding.as_ref().is_some_and(|b| b.group == 0 && b.binding == binding))
}

fn has_fn(compiled: &Compiled, needle: &str) -> bool {
    compiled
        .module
        .functions
        .iter()
        .any(|(_, f)| f.name.as_deref().is_some_and(|n| n.contains(needle)))
}

/// Every world material with the physical light loop as the game composes it (nvforever
/// lights.rs): the bounce light's physical hook is in every Physical lighting run, ungated
/// without authored reflections and gated, with the reflection gate after it, with them. Each
/// compiles with and without an environment map, and where the game gives it `NVF_RTGI_VOLUME`
/// (a NIF surface, nvf_assets `reads_rtgi_volume`) with the volume's def as well, reading the
/// volume through `nvf_rtgi_physical`. The landscape, grass, trees and Bevy's own material never
/// get the def, but compile with the hooked text all the same.
#[test]
fn every_world_material_compiles_with_physical_pbr() {
    for gate in [false, true] {
        let mut compiler = if gate { Compiler::with_physical_pbr_and_gate() } else { Compiler::with_physical_pbr() };
        // (shader, defs, whether the game may give it the volume's def)
        for (shader, extra, reads) in [
            ("nvf_assets/nif_material.wesl", &["NVF_PHYSICAL_PBR"][..], true),
            ("nvf_assets/nif_material.wesl", &["NVF_PHYSICAL_PBR", "MAY_DISCARD"][..], true),
            ("nvf_assets/nif_material.wesl", &["NVF_PHYSICAL_PBR", "TERRAIN_LAYER", "BLEND_ALPHA"][..], false),
            ("nvf_assets/nif_material.wesl", &["NVF_PHYSICAL_PBR", "FIRST_PERSON_DEPTH"][..], false),
            (
                "nvf_assets/nif_material.wesl",
                &["NVF_PHYSICAL_PBR", "FIRST_PERSON_DEPTH", "SHADE_LIGHT"][..],
                false,
            ),
            ("nvforever/terrain.wesl", &["NVF_PHYSICAL_PBR"][..], false),
            ("nvforever/grass.wesl", &[][..], false),
            // Canopy shading (part 3b of #3828's split).
            ("nvforever/grass.wesl", &["NVF_PHYSICAL_PBR", "NVF_CANOPY", "VERTEX_UVS_B", "VERTEX_COLORS"][..], false),
            ("nvforever/tree.wesl", &["TREE_LEAVES"][..], false),
            ("nvforever/tree.wesl", &["TREE_LEAVES", "NVF_PHYSICAL_PBR", "NVF_CANOPY", "VERTEX_UVS_B", "VERTEX_COLORS"][..], false),
            ("nvforever/tree.wesl", &["TREE_LEAVES", "NVF_CROWN_SHADOW"][..], false),
            ("bevy_pbr/render/pbr.wesl", &[][..], false),
        ] {
            let nif = shader == "nvf_assets/nif_material.wesl";
            for reflect in [false, true] {
                // The opt-in def is a NIF surface's alone, and acts only with the gate.
                if reflect && !(gate && nif) {
                    continue;
                }
                for env_map in [false, true] {
                    for rtgi in [false, true] {
                        if rtgi && !reads {
                            continue;
                        }
                        // The ambient occlusion's hook into the physical light loop comes with
                        // #3828's split part 2 (#4287), which makes this a loop over
                        // `[false, true]` again.
                        #[allow(clippy::single_element_loop)]
                        for on in [false] {
                            let mut defs = extra.to_vec();
                            defs.push("DISTANCE_FOG");
                            if env_map {
                                defs.push("ENVIRONMENT_MAP");
                            }
                            if on {
                                defs.push("NVF_AMBIENT_OCCLUSION");
                            }
                            if reflect {
                                defs.push("NVF_PBR_REFLECT");
                            }
                            if rtgi {
                                defs.push("NVF_RTGI_VOLUME");
                            }
                            let compiled = compiler.compile(shader, &defs);
                            let at = format!("{shader} {defs:?} (gate {gate})");
                            assert_eq!(binds(&compiled, 43), on, "{at}: the uniform at binding 43");
                            let first_person = defs.contains(&"FIRST_PERSON_DEPTH");
                            assert_eq!(binds(&compiled, 44), on && !first_person, "{at}: the texture at binding 44");
                            assert!(has_fn(&compiled, "Fd_OrenNayar"), "{at}: Fd_OrenNayar present in Naga module");
                            assert!(has_fn(&compiled, "nvf_dielectric_E"), "{at}: nvf_dielectric_E present in Naga module");
                            assert_eq!(
                                has_fn(&compiled, "nvf_specular_ao"),
                                env_map && on,
                                "{at}: nvf_specular_ao present iff ENVIRONMENT_MAP && NVF_AMBIENT_OCCLUSION"
                            );
                            assert_eq!(
                                has_fn(&compiled, "nvf_physical_occlusion"),
                                on && !first_person,
                                "{at}: nvf_physical_occlusion present iff NVF_AMBIENT_OCCLUSION && !FIRST_PERSON_DEPTH"
                            );
                            // The hooked lines act only under the volume's def; with it the
                            // physical bounce reads the volume (the uniform at 47, its texture
                            // and sampler at 48 and 49), never the display-value light.
                            assert_eq!(has_fn(&compiled, "nvf_rtgi_physical"), rtgi, "{at}: the physical bounce");
                            assert!(!has_fn(&compiled, "nvf_rtgi_light"), "{at}: not the display-value light");
                            for binding in [47, 48, 49] {
                                assert_eq!(binds(&compiled, binding), rtgi, "{at}: binding {binding}");
                            }
                            assert!(
                                compiled.module.entry_points.iter().any(|e| e.stage == naga::ShaderStage::Fragment),
                                "{at}: a fragment entry point"
                            );
                        }
                    }
                }
            }
        }
    }
}

#[test]
fn sky_shader_validates_with_and_without_premultiply_alpha() {
    let mut compiler = Compiler::with_physical_pbr();
    for defs in [&[][..], &["PREMULTIPLY_ALPHA", "BLEND_PREMULTIPLIED_ALPHA"][..]] {
        let compiled = compiler.compile("nvforever/sky.wesl", defs);
        assert!(
            has_fn(&compiled, "tony_inverse_rgb"),
            "nvforever/sky.wesl {defs:?}: tony_inverse_rgb present in Naga module"
        );
        assert!(
            has_fn(&compiled, "eval_physical_sky"),
            "nvforever/sky.wesl {defs:?}: eval_physical_sky present in Naga module"
        );
        assert!(
            compiled
                .module
                .entry_points
                .iter()
                .any(|e| e.stage == naga::ShaderStage::Fragment),
            "nvforever/sky.wesl {defs:?}: a fragment entry point"
        );
    }
}

#[test]
fn imagespace_shader_validates_under_physical_pbr() {
    let mut compiler = Compiler::with_physical_pbr();
    compiler.register(
        "bevy_core_pipeline/fullscreen_vertex_shader.wesl",
        "struct FullscreenVertexOutput {\n    @builtin(position) position: vec4<f32>,\n    @location(0) uv: vec2<f32>,\n};\n".into(),
    );
    let compiled = compiler.compile("nvforever/imagespace.wesl", &[]);
    assert!(binds(&compiled, 0) && binds(&compiled, 2), "screen and grade bindings present");
    assert!(
        compiled
            .module
            .entry_points
            .iter()
            .any(|e| e.stage == naga::ShaderStage::Fragment),
        "nvforever/imagespace.wesl: a fragment entry point"
    );
}

#[test]
fn blend_multiply_decals_attenuate_with_fog_transmittance() {
    for physical_pbr in [false, true] {
        let mut compiler = if physical_pbr {
            Compiler::with_physical_pbr()
        } else {
            Compiler::with_ambient_occlusion_hook()
        };
        for defs in [
            &["BLEND_MULTIPLY"][..],
            &["BLEND_MULTIPLY", "DISTANCE_FOG"][..],
        ] {
            let mut full_defs = defs.to_vec();
            if physical_pbr {
                full_defs.push("NVF_PHYSICAL_PBR");
            }
            let compiled = compiler.compile("nvf_assets/nif_material.wesl", &full_defs);
            assert!(
                compiled
                    .module
                    .entry_points
                    .iter()
                    .any(|e| e.stage == naga::ShaderStage::Fragment),
                "physical={physical_pbr} {full_defs:?}: fragment validates"
            );
        }
    }
}

/// Physical lighting with authored reflections: the gated light loop compiles for an authored
/// material (NVF_PBR_REFLECT, the cube) and any other (the flat ambient), with and without
/// an environment map in the view.
#[test]
fn the_gated_physical_light_loop_compiles_with_and_without_the_opt_in() {
    let mut compiler = support::Compiler::with_physical_pbr_and_gate();
    for reflect in [false, true] {
        for env_map in [false, true] {
            let mut defs = vec!["NVF_PHYSICAL_PBR", "DISTANCE_FOG"];
            if env_map {
                defs.push("ENVIRONMENT_MAP");
            }
            if reflect {
                defs.push("NVF_PBR_REFLECT");
            }
            let compiled = compiler.compile("nvf_assets/nif_material.wesl", &defs);
            assert!(
                compiled.module.entry_points.iter().any(|e| e.stage == naga::ShaderStage::Fragment),
                "{defs:?}: a fragment entry point"
            );
        }
    }
}

#[test]
fn split_skin_and_bounce_share_the_physical_light_loop() {
    let mut compiler = Compiler::with_sss(true);
    let defs = ["NVF_PHYSICAL_PBR", "ENVIRONMENT_MAP", "NVF_SKIN_SSS", "NVF_SKIN_SPLIT", "NVF_SKIN_ALBEDO", "DEPTH_PREPASS", "NVF_RTGI_VOLUME"];
    let compiled = compiler.compile("nvf_assets/nif_material.wesl", &defs);
    assert!(has_fn(&compiled, "nvf_rtgi_physical") && has_fn(&compiled, "nvf_skin_post_scatter"));
    for binding in [47, 48, 49, 51, 52] {
        assert!(binds(&compiled, binding), "binding {binding}");
    }
}

/// Physical lighting without authored reflections, with the bounce light's physical hook
/// (nvforever rtgi_volume/hook.rs `PHYSICAL_HOOK_EDITS`): a NIF material compiles with the
/// volume's def, with and without an environment map in the view; where the view has a cube its
/// diffuse light, and where it has none the flat ambient, goes through `nvf_rtgi_physical`,
/// which reads the volume (bindings 47-49).
#[test]
fn the_physical_light_loop_compiles_with_the_rtgi_volume() {
    let mut compiler = Compiler::with_physical_pbr_and_rtgi();
    for extra in [&[][..], &["MAY_DISCARD"][..]] {
        for env_map in [false, true] {
            for rtgi in [false, true] {
                let mut defs = vec!["NVF_PHYSICAL_PBR", "DISTANCE_FOG"];
                defs.extend_from_slice(extra);
                if env_map {
                    defs.push("ENVIRONMENT_MAP");
                }
                if rtgi {
                    defs.push("NVF_RTGI_VOLUME");
                }
                let compiled = compiler.compile("nvf_assets/nif_material.wesl", &defs);
                assert!(
                    compiled.module.entry_points.iter().any(|e| e.stage == naga::ShaderStage::Fragment),
                    "{defs:?}: a fragment entry point"
                );
                // The uniform for F8's views wherever the def is; the texture and sampler
                // where the cube's diffuse line or the flat ambient's reads the volume, which
                // is with and without an environment map now.
                assert_eq!(binds(&compiled, 47), rtgi, "{defs:?}: binding 47");
                for binding in [48, 49] {
                    assert_eq!(binds(&compiled, binding), rtgi, "{defs:?}: binding {binding}");
                }
                assert_eq!(has_fn(&compiled, "nvf_rtgi_physical"), rtgi, "{defs:?}: the physical bounce");
                assert!(!has_fn(&compiled, "nvf_rtgi_light"), "{defs:?}: not the display-value light");
            }
        }
    }
}

/// Physical lighting with authored reflections (the reflection gate, the default), with the
/// bounce light's gated physical hook (nvforever rtgi_volume/hook.rs
/// `PHYSICAL_GATED_HOOK_EDITS`) before the gate: a NIF material compiles with the volume's def
/// for an authored material (the opt-in def `NVF_PBR_REFLECT`: the cube's diffuse line and the
/// cubeless view's flat ambient) and a plain surface (the flat ambient), with and without an
/// environment map in the view; in every one of them a stand-in for the room's ambient goes
/// through `nvf_rtgi_physical`, which reads the volume (bindings 47-49).
#[test]
fn the_gated_physical_light_loop_compiles_with_the_rtgi_volume() {
    let mut compiler = Compiler::with_physical_pbr_gate_and_rtgi();
    for extra in [&[][..], &["MAY_DISCARD"][..]] {
        for reflect in [false, true] {
            for env_map in [false, true] {
                for rtgi in [false, true] {
                    let mut defs = vec!["NVF_PHYSICAL_PBR", "DISTANCE_FOG"];
                    defs.extend_from_slice(extra);
                    if reflect {
                        defs.push("NVF_PBR_REFLECT");
                    }
                    if env_map {
                        defs.push("ENVIRONMENT_MAP");
                    }
                    if rtgi {
                        defs.push("NVF_RTGI_VOLUME");
                    }
                    let compiled = compiler.compile("nvf_assets/nif_material.wesl", &defs);
                    assert!(
                        compiled.module.entry_points.iter().any(|e| e.stage == naga::ShaderStage::Fragment),
                        "{defs:?}: a fragment entry point"
                    );
                    assert_eq!(binds(&compiled, 47), rtgi, "{defs:?}: binding 47");
                    for binding in [48, 49] {
                        assert_eq!(binds(&compiled, binding), rtgi, "{defs:?}: binding {binding}");
                    }
                    assert_eq!(has_fn(&compiled, "nvf_rtgi_physical"), rtgi, "{defs:?}: the physical bounce");
                    assert!(!has_fn(&compiled, "nvf_rtgi_light"), "{defs:?}: not the display-value light");
                }
            }
        }
    }
}
