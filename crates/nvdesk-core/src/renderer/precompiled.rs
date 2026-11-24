#[derive(Debug)]
pub struct ShaderAssets {
    pub name: &'static str,
    pub vertex_spirv: &'static [u8],
    pub fragment_spirv: &'static [u8],
    #[cfg(target_os = "linux")]
    pub gnome_glsl: &'static str,
    #[cfg(target_os = "linux")]
    pub plasma_vertex_qsb: &'static [u8],
    #[cfg(target_os = "linux")]
    pub plasma_fragment_qsb: &'static [u8],
}

impl ShaderAssets {
    #[cfg(not(target_os = "linux"))]
    pub const fn new(
        name: &'static str,
        vertex_spirv: &'static [u8],
        fragment_spirv: &'static [u8],
    ) -> Self {
        Self {
            name,
            vertex_spirv,
            fragment_spirv,
        }
    }

    #[cfg(target_os = "linux")]
    pub const fn new(
        name: &'static str,
        vertex_spirv: &'static [u8],
        fragment_spirv: &'static [u8],
        gnome_glsl: &'static str,
        plasma_vertex_qsb: &'static [u8],
        plasma_fragment_qsb: &'static [u8],
    ) -> Self {
        Self {
            name,
            vertex_spirv,
            fragment_spirv,
            gnome_glsl,
            plasma_vertex_qsb,
            plasma_fragment_qsb,
        }
    }
}

pub static PRECOMPILED_SHADERS: &[ShaderAssets] =
    include!(concat!(env!("OUT_DIR"), "/precompiled_shaders.rs"));

/// Built-in scene presets. Each entry is a scene source from `scenes/*.scene.json`
/// flattened at build time into one fragment shader; the runtime treats them
/// exactly like a shader core.
pub static PRECOMPILED_SCENES: &[ShaderAssets] =
    include!(concat!(env!("OUT_DIR"), "/precompiled_scenes.rs"));

static SCENE_TITLES: &[(&str, &str)] =
    include!(concat!(env!("OUT_DIR"), "/scene_titles.rs"));

pub fn shader_assets(name: &str) -> Option<&'static ShaderAssets> {
    PRECOMPILED_SHADERS
        .iter()
        .find(|shader| shader.name == name)
}

pub fn shader_names() -> Vec<&'static str> {
    PRECOMPILED_SHADERS
        .iter()
        .map(|shader| shader.name)
        .collect()
}

pub fn scene_assets(name: &str) -> Option<&'static ShaderAssets> {
    PRECOMPILED_SCENES
        .iter()
        .find(|scene| scene.name == name)
}

pub fn scene_names() -> Vec<&'static str> {
    PRECOMPILED_SCENES.iter().map(|scene| scene.name).collect()
}

/// Every selectable renderer preset: curated scenes first, then shader cores.
pub fn render_presets() -> Vec<(&'static str, &'static str)> {
    let mut presets = SCENE_TITLES.to_vec();
    presets.extend(
        PRECOMPILED_SHADERS
            .iter()
            .map(|shader| (shader.name, shader_title(shader.name))),
    );
    presets
}

fn shader_title(name: &'static str) -> &'static str {
    match name {
        "gradient_glossy" => "Gradient Glossy",
        "limestone_cave" => "Limestone Cave",
        "dither_asci_1" => "Dither ASCII I",
        "dither_asci_2" => "Dither ASCII II",
        "dither_warp" => "Dither Warp",
        "silk" => "Silk",
        _ => name,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const REQUIRED_SCENES: [&str; 18] = [
        "alpine_dawn",
        "amber_grove",
        "aurora_glass",
        "aurora_night",
        "black_hole",
        "cave_glow",
        "deep_ocean",
        "deep_space",
        "firefly_dusk",
        "moon_tide",
        "mono_dither",
        "plasma_flow",
        "rain_glass",
        "sky_cycle",
        "star_drift",
        "star_nest",
        "storm_night",
        "sunset_tide",
    ];

    #[test]
    fn builtin_scene_presets_are_embedded() {
        let names = scene_names();
        for preset in REQUIRED_SCENES {
            assert!(
                names.contains(&preset),
                "scene preset {preset} is missing; embedded scenes: {names:?}"
            );
            let assets = scene_assets(preset).expect("scene lookup must succeed");
            assert!(!assets.vertex_spirv.is_empty());
            assert!(!assets.fragment_spirv.is_empty());
        }
    }

    #[test]
    fn scenes_do_not_shadow_shader_cores() {
        for name in scene_names() {
            assert!(
                shader_assets(name).is_none(),
                "scene {name} collides with a shader core of the same name"
            );
        }
    }

    #[test]
    fn render_presets_have_unique_ids_and_titles() {
        let presets = render_presets();
        let mut seen = std::collections::BTreeSet::new();
        for (id, title) in &presets {
            assert!(!title.is_empty(), "preset {id} has an empty title");
            assert!(seen.insert(*id), "duplicate preset id {id}");
        }
        assert!(presets.iter().any(|(id, _)| *id == "moon_tide"));
        assert!(presets.iter().any(|(id, _)| *id == "silk"));
    }
}
