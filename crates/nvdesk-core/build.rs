use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use naga::back::spv;
use naga::front::glsl;
use naga::valid::{Capabilities, ValidationFlags, Validator};
use naga::ShaderStage;
use serde::{Deserialize, Serialize};
use serde_json::Value;

const SHADER_VERTEX_SOURCE: &str = r#"#version 450
layout(location = 0) out vec2 aura_uv;

void main() {
    vec2 position;
    if (gl_VertexIndex == 0) {
        position = vec2(-1.0, -1.0);
    } else if (gl_VertexIndex == 1) {
        position = vec2(3.0, -1.0);
    } else {
        position = vec2(-1.0, 3.0);
    }
    aura_uv = position * 0.5 + 0.5;
    gl_Position = vec4(position, 0.0, 1.0);
}
"#;

const SHADER_UNIFORMS_SOURCE: &str = r#"
struct NvdeskUniforms {
    float time_seconds;
    float frame_index;
    float mouse_enabled;
    float padding;
    vec4 resolution;
    vec4 mouse;
};
"#;

const VULKAN_FRAGMENT_PREFIX: &str = r#"#version 450
layout(set = 0, binding = 0, std140) uniform NvdeskUniformBlock {
    float time_seconds;
    float frame_index;
    float mouse_enabled;
    float padding;
    vec4 resolution;
    vec4 mouse;
} aura_uniforms;
layout(location = 0) out vec4 aura_output;
"#;

const VULKAN_FRAGMENT_SUFFIX: &str = r#"
void main() {
    NvdeskUniforms uniforms = NvdeskUniforms(
        aura_uniforms.time_seconds,
        aura_uniforms.frame_index,
        aura_uniforms.mouse_enabled,
        aura_uniforms.padding,
        aura_uniforms.resolution,
        aura_uniforms.mouse
    );
    aura_output = aura_main(gl_FragCoord.xy + aura_uniforms.resolution.zw, uniforms);
}
"#;

fn main() {
    println!("cargo:rerun-if-changed=assets/tray.png");
    println!("cargo:rerun-if-changed=assets/menu-next-background.png");
    println!("cargo:rerun-if-changed=assets/menu-refresh.png");
    println!("cargo:rerun-if-changed=assets/rotate-reload.png");
    println!("cargo:rerun-if-changed=assets/menu-settings.png");
    println!("cargo:rerun-if-changed=assets/menu-exit.png");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=.git/HEAD");
    println!("cargo:rerun-if-env-changed=NVDESK_VERSION_PRERELEASE");
    println!("cargo:rerun-if-env-changed=NVDESK_VERSION_METADATA");
    println!("cargo:rerun-if-env-changed=NVDESK_BUILD_DATE");
    println!("cargo:rerun-if-env-changed=QSB");

    let manifest_dir =
        PathBuf::from(std::env::var("CARGO_MANIFEST_DIR").expect("CARGO_MANIFEST_DIR is required"));
    emit_version_metadata(&manifest_dir);

    let out_dir = PathBuf::from(
        std::env::var("OUT_DIR").expect("OUT_DIR is required for resource generation"),
    );

    let target = std::env::var("TARGET").unwrap_or_default();
    compile_precompiled_shaders(&manifest_dir, &out_dir, &target);
}

fn compile_precompiled_shaders(manifest_dir: &Path, out_dir: &Path, target: &str) {
    let cores_dir = manifest_dir
        .join("..")
        .join("..")
        .join("shaders")
        .join("cores");
    println!("cargo:rerun-if-changed={}", cores_dir.display());
    let shader_cores = discover_shader_cores(&cores_dir);
    if shader_cores.is_empty() {
        panic!("no .glsl shader cores found in {}", cores_dir.display());
    }

    let compiled_dir = out_dir.join("precompiled_shaders");
    fs::create_dir_all(&compiled_dir)
        .unwrap_or_else(|error| panic!("failed to create {}: {}", compiled_dir.display(), error));

    let vertex_spv = compiled_dir.join("aura_vertex.spv");
    compile_glsl_to_spirv(
        "shared vertex",
        SHADER_VERTEX_SOURCE,
        ShaderStage::Vertex,
        "main",
        &vertex_spv,
    );

    let linux_target = target.contains("linux");
    let qsb = linux_target.then(find_qsb).flatten();
    if linux_target && qsb.is_none() {
        panic!("Qt Shader Tools qsb is required for Plasma shader support; set QSB to its path");
    }

    let mut compiled = Vec::with_capacity(shader_cores.len());
    let mut core_sources = Vec::with_capacity(shader_cores.len());
    for (shader_name, core_path) in shader_cores {
        let core = fs::read_to_string(&core_path)
            .unwrap_or_else(|error| panic!("failed to read {}: {}", core_path.display(), error));
        core_sources.push((shader_name.clone(), core.clone()));
        let fragment_source = format!(
            "{VULKAN_FRAGMENT_PREFIX}\n{SHADER_UNIFORMS_SOURCE}\n{core}\n{VULKAN_FRAGMENT_SUFFIX}"
        );
        let fragment_spv = compiled_dir.join(format!("{shader_name}.fragment.spv"));
        compile_glsl_to_spirv(
            &shader_name,
            &fragment_source,
            ShaderStage::Fragment,
            "main",
            &fragment_spv,
        );

        let mut linux_assets = None;
        if let Some(qsb) = qsb.as_ref() {
            linux_assets = Some(generate_linux_shader_assets(
                &compiled_dir,
                &shader_name,
                &core,
                qsb,
            ));
        }
        compiled.push(CompiledShader {
            name: shader_name,
            vertex_spv: vertex_spv.clone(),
            fragment_spv,
            linux: linux_assets,
        });
    }

    write_shader_registry(out_dir, &compiled, linux_target);
    compile_scene_presets(
        manifest_dir,
        out_dir,
        linux_target,
        qsb.as_deref(),
        &core_sources,
    );
}

#[derive(Debug)]
struct CompiledShader {
    name: String,
    vertex_spv: PathBuf,
    fragment_spv: PathBuf,
    linux: Option<LinuxShaderAssets>,
}

#[derive(Debug)]
struct LinuxShaderAssets {
    gnome_glsl: PathBuf,
    plasma_vertex_qsb: PathBuf,
    plasma_fragment_qsb: PathBuf,
}

fn discover_shader_cores(cores_dir: &Path) -> Vec<(String, PathBuf)> {
    let entries = fs::read_dir(cores_dir)
        .unwrap_or_else(|error| panic!("failed to read {}: {}", cores_dir.display(), error));
    let mut cores = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.extension().and_then(|value| value.to_str()) == Some("glsl"))
        .filter_map(|path| {
            let name = path.file_stem()?.to_str()?.to_string();
            Some((name, path))
        })
        .collect::<Vec<_>>();
    cores.sort_by(|left, right| left.0.cmp(&right.0));
    cores
}

fn compile_glsl_to_spirv(
    label: &str,
    source: &str,
    stage: ShaderStage,
    entry_point: &str,
    output: &Path,
) {
    let mut frontend = glsl::Frontend::default();
    let module = frontend
        .parse(&glsl::Options::from(stage), source)
        .unwrap_or_else(|errors| panic!("failed to parse {label} GLSL: {errors}"));
    let info = Validator::new(ValidationFlags::all(), Capabilities::all())
        .validate(&module)
        .unwrap_or_else(|error| panic!("failed to validate {label} GLSL: {error}"));
    let options = spv::Options {
        lang_version: (1, 3),
        ..Default::default()
    };
    let words = spv::write_vec(
        &module,
        &info,
        &options,
        Some(&spv::PipelineOptions {
            shader_stage: stage,
            entry_point: entry_point.to_string(),
        }),
    )
    .unwrap_or_else(|error| panic!("failed to emit {label} SPIR-V: {error}"));
    let mut bytes = Vec::with_capacity(words.len() * size_of::<u32>());
    for word in words {
        bytes.extend_from_slice(&word.to_le_bytes());
    }
    fs::write(output, bytes)
        .unwrap_or_else(|error| panic!("failed to write {}: {}", output.display(), error));
}

fn write_shader_registry(out_dir: &Path, compiled: &[CompiledShader], linux_target: bool) {
    write_registry(
        out_dir,
        "precompiled_shaders.rs",
        "PRECOMPILED_SHADERS",
        compiled,
        linux_target,
    );
}

fn write_registry(
    out_dir: &Path,
    file_name: &str,
    static_name: &str,
    compiled: &[CompiledShader],
    linux_target: bool,
) {
    let mut source = String::from("&[\n");
    for shader in compiled {
        let name = shader.name.replace('"', "\\\"");
        let vertex = rust_path_literal(&shader.vertex_spv);
        let fragment = rust_path_literal(&shader.fragment_spv);
        if linux_target {
            let linux = shader
                .linux
                .as_ref()
                .expect("Linux assets must be generated");
            let gnome = rust_path_literal(&linux.gnome_glsl);
            let plasma_vertex = rust_path_literal(&linux.plasma_vertex_qsb);
            let plasma_fragment = rust_path_literal(&linux.plasma_fragment_qsb);
            source.push_str(&format!(
                "    ShaderAssets::new(\"{name}\", include_bytes!(\"{vertex}\"), include_bytes!(\"{fragment}\"), include_str!(\"{gnome}\"), include_bytes!(\"{plasma_vertex}\"), include_bytes!(\"{plasma_fragment}\")),\n"
            ));
        } else {
            source.push_str(&format!(
                "    ShaderAssets::new(\"{name}\", include_bytes!(\"{vertex}\"), include_bytes!(\"{fragment}\")),\n"
            ));
        }
    }
    source.push_str("]\n");

    let registry_path = out_dir.join(file_name);
    fs::write(&registry_path, source).unwrap_or_else(|error| {
        panic!(
            "failed to write {static_name} registry {}: {}",
            registry_path.display(),
            error
        )
    });
}

// --- scene presets ----------------------------------------------------------

const SCENE_IR_VERSION: &str = "0.1.0";
const SUPPORTED_EFFECTS: [&str; 3] = ["gradient", "grain", "vignette"];

/// One `scenes/*.scene.json` source. This is the authoring layer; the compiler
/// flattens it into an IR and a single composed fragment shader.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SceneSource {
    preset: String,
    #[serde(default)]
    title: Option<String>,
    base: String,
    #[serde(default)]
    credit: Option<String>,
    layers: Vec<SceneLayer>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct SceneLayer {
    effect: String,
    #[serde(default = "default_opacity")]
    opacity: f32,
    #[serde(default)]
    params: serde_json::Map<String, Value>,
}

fn default_opacity() -> f32 {
    1.0
}

/// The resolved intermediate representation written to `OUT/scene_ir/`. It is
/// not shipped or parsed at runtime: the runtime only sees the compiled SPIR-V.
#[derive(Serialize)]
struct SceneIr<'a> {
    ir_version: &'a str,
    compiler: String,
    preset: &'a str,
    title: &'a str,
    base: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    credit: Option<String>,
    passes: Vec<SceneIrPass<'a>>,
}

#[derive(Serialize)]
struct SceneIrPass<'a> {
    effect: &'a str,
    opacity: f32,
    params: &'a serde_json::Map<String, Value>,
}

fn compile_scene_presets(
    manifest_dir: &Path,
    out_dir: &Path,
    linux_target: bool,
    qsb: Option<&Path>,
    core_sources: &[(String, String)],
) {
    let scenes_dir = manifest_dir.join("..").join("..").join("scenes");
    let effects_dir = manifest_dir
        .join("..")
        .join("..")
        .join("shaders")
        .join("effects");
    let scene_cores_dir = manifest_dir
        .join("..")
        .join("..")
        .join("shaders")
        .join("scene-cores");
    println!("cargo:rerun-if-changed={}", scenes_dir.display());
    println!("cargo:rerun-if-changed={}", effects_dir.display());
    println!("cargo:rerun-if-changed={}", scene_cores_dir.display());

    let scene_files = discover_scene_files(&scenes_dir);
    if scene_files.is_empty() {
        panic!("no *.scene.json presets found in {}", scenes_dir.display());
    }

    let compiled_dir = out_dir.join("precompiled_shaders");
    fs::create_dir_all(&compiled_dir)
        .unwrap_or_else(|error| panic!("failed to create {}: {}", compiled_dir.display(), error));
    let vertex_spv = compiled_dir.join("aura_vertex.spv");
    let ir_dir = out_dir.join("scene_ir");
    fs::create_dir_all(&ir_dir)
        .unwrap_or_else(|error| panic!("failed to create {}: {}", ir_dir.display(), error));

    let mut compiled = Vec::with_capacity(scene_files.len());
    let mut scene_titles = Vec::with_capacity(scene_files.len());
    let mut seen_presets = BTreeSet::new();

    for (file_preset, path) in scene_files {
        let raw = fs::read_to_string(&path)
            .unwrap_or_else(|error| panic!("failed to read {}: {}", path.display(), error));
        let scene: SceneSource = serde_json::from_str(&raw)
            .unwrap_or_else(|error| panic!("failed to parse {}: {}", path.display(), error));

        if scene.preset != file_preset {
            panic!(
                "{} declares preset {:?}; the file name implies {:?}",
                path.display(),
                scene.preset,
                file_preset
            );
        }
        if !scene
            .preset
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '_')
        {
            panic!(
                "{}: preset names must use lowercase ASCII letters, digits or underscores",
                path.display()
            );
        }
        if !seen_presets.insert(scene.preset.clone()) {
            panic!("duplicate scene preset {:?}", scene.preset);
        }
        if core_sources
            .iter()
            .any(|(shader_name, _)| shader_name == &scene.preset)
        {
            panic!(
                "scene preset {:?} collides with a shader core name",
                scene.preset
            );
        }

        let base_source = core_sources
            .iter()
            .find(|(shader_name, _)| shader_name == &scene.base)
            .map(|(_, source)| source.clone())
            .or_else(|| {
                let path = scene_cores_dir.join(format!("{}.glsl", scene.base));
                fs::read_to_string(&path).ok()
            })
            .unwrap_or_else(|| {
                let mut available = core_sources
                    .iter()
                    .map(|(shader_name, _)| shader_name.as_str().to_string())
                    .chain(
                        fs::read_dir(&scene_cores_dir)
                            .ok()
                            .into_iter()
                            .flatten()
                            .filter_map(|entry| entry.ok())
                            .filter_map(|entry| {
                                let path = entry.path();
                                path.file_stem()?.to_str().map(str::to_string)
                            }),
                    )
                    .collect::<Vec<_>>();
                available.sort();
                panic!(
                    "{}: unknown base shader {:?}; available shader cores and scene cores: {}",
                    scene.preset,
                    scene.base,
                    available.join(", ")
                )
            });
        if base_source.matches("aura_main(").count() != 1 {
            panic!(
                "base shader {:?} must define aura_main exactly once",
                scene.base
            );
        }
        let base_function = base_source.replace("aura_main(", "aura_scene_base(");

        let mut used_effects = BTreeSet::new();
        let mut calls = Vec::with_capacity(scene.layers.len());
        let mut ir_passes = Vec::with_capacity(scene.layers.len());

        for (index, layer) in scene.layers.iter().enumerate() {
            let context = format!("{} layer {} ({})", scene.preset, index, layer.effect);
            if !layer.opacity.is_finite() || !(0.0..=1.0).contains(&layer.opacity) {
                panic!("{context}: opacity must be within 0..=1");
            }
            let call = match layer.effect.as_str() {
                "gradient" => {
                    ensure_params(&layer.params, &["top", "bottom"], &context);
                    let top = read_color(&layer.params, "top", &context);
                    let bottom = read_color(&layer.params, "bottom", &context);
                    format!(
                        "aura_effect_gradient(color, uv, {}, {}, {})",
                        glsl_float(layer.opacity),
                        vec4_literal(top),
                        vec4_literal(bottom)
                    )
                }
                "vignette" => {
                    ensure_params(&layer.params, &["strength"], &context);
                    let strength = read_number(&layer.params, "strength", &context, 0.0, 1.0);
                    format!(
                        "aura_effect_vignette(color, uv, {}, {})",
                        glsl_float(layer.opacity),
                        glsl_float(strength)
                    )
                }
                "grain" => {
                    ensure_params(&layer.params, &["amount"], &context);
                    let amount = read_number(&layer.params, "amount", &context, 0.0, 0.2);
                    format!(
                        "aura_effect_grain(color, uv, resolution, {}, {}, uniforms.frame_index)",
                        glsl_float(layer.opacity),
                        glsl_float(amount)
                    )
                }
                other => panic!(
                    "{context}: unknown effect {:?}; supported effects: {}",
                    other,
                    SUPPORTED_EFFECTS.join(", ")
                ),
            };
            used_effects.insert(layer.effect.as_str());
            calls.push(call);
            ir_passes.push(SceneIrPass {
                effect: &layer.effect,
                opacity: layer.opacity,
                params: &layer.params,
            });
        }

        let mut body = String::new();
        body.push_str(&base_function);
        if !body.ends_with('\n') {
            body.push('\n');
        }
        for effect in &used_effects {
            let effect_path = effects_dir.join(format!("{effect}.glsl"));
            let effect_source = fs::read_to_string(&effect_path).unwrap_or_else(|error| {
                panic!(
                    "{}: failed to read effect {}: {}",
                    scene.preset,
                    effect_path.display(),
                    error
                )
            });
            body.push('\n');
            body.push_str(&effect_source);
            if !body.ends_with('\n') {
                body.push('\n');
            }
        }

        body.push_str(
            "\nvec4 aura_main(vec2 fragCoord, NvdeskUniforms uniforms) {\n    vec2 resolution = max(uniforms.resolution.xy, vec2(1.0));\n    vec2 uv = clamp(fragCoord / resolution, vec2(0.0), vec2(1.0));\n    vec4 color = aura_scene_base(fragCoord, uniforms);\n",
        );
        for call in &calls {
            body.push_str("    color = ");
            body.push_str(call);
            body.push_str(";\n");
        }
        body.push_str("    return color;\n}\n");

        let title = scene
            .title
            .clone()
            .unwrap_or_else(|| title_from_preset(&scene.preset));
        let ir = SceneIr {
            ir_version: SCENE_IR_VERSION,
            compiler: format!("nvdesk-core {}", env!("CARGO_PKG_VERSION")),
            preset: &scene.preset,
            title: &title,
            base: &scene.base,
            credit: scene.credit.clone(),
            passes: ir_passes,
        };
        let ir_path = ir_dir.join(format!("{}.json", scene.preset));
        fs::write(
            &ir_path,
            serde_json::to_string_pretty(&ir).unwrap_or_else(|error| {
                panic!("failed to serialize {}: {}", ir_path.display(), error)
            }),
        )
        .unwrap_or_else(|error| panic!("failed to write {}: {}", ir_path.display(), error));

        let fragment_source = format!(
            "{VULKAN_FRAGMENT_PREFIX}\n{SHADER_UNIFORMS_SOURCE}\n{body}\n{VULKAN_FRAGMENT_SUFFIX}"
        );
        let glsl_path = ir_dir.join(format!("{}.frag.glsl", scene.preset));
        fs::write(&glsl_path, &fragment_source)
            .unwrap_or_else(|error| panic!("failed to write {}: {}", glsl_path.display(), error));
        let fragment_spv = compiled_dir.join(format!("{}.fragment.spv", scene.preset));
        compile_glsl_to_spirv(
            &scene.preset,
            &fragment_source,
            ShaderStage::Fragment,
            "main",
            &fragment_spv,
        );

        let mut linux_assets = None;
        if let Some(qsb) = qsb {
            linux_assets = Some(generate_linux_shader_assets(
                &compiled_dir,
                &scene.preset,
                &body,
                qsb,
            ));
        }

        scene_titles.push((scene.preset.clone(), title));
        compiled.push(CompiledShader {
            name: scene.preset,
            vertex_spv: vertex_spv.clone(),
            fragment_spv,
            linux: linux_assets,
        });
    }

    write_registry(
        out_dir,
        "precompiled_scenes.rs",
        "PRECOMPILED_SCENES",
        &compiled,
        linux_target,
    );
    write_scene_titles(out_dir, &scene_titles);
}

fn write_scene_titles(out_dir: &Path, titles: &[(String, String)]) {
    let mut source = String::from("&[\n");
    for (preset, title) in titles {
        source.push_str(&format!(
            "    (\"{}\", \"{}\"),\n",
            preset.replace('"', "\\\""),
            title.replace('"', "\\\"")
        ));
    }
    source.push_str("]\n");

    let path = out_dir.join("scene_titles.rs");
    fs::write(&path, source)
        .unwrap_or_else(|error| panic!("failed to write {}: {}", path.display(), error));
}

fn title_from_preset(preset: &str) -> String {
    preset
        .split('_')
        .filter(|part| !part.is_empty())
        .map(|part| {
            let mut chars = part.chars();
            match chars.next() {
                Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
                None => String::new(),
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn discover_scene_files(dir: &Path) -> Vec<(String, PathBuf)> {
    let entries = fs::read_dir(dir)
        .unwrap_or_else(|error| panic!("failed to read {}: {}", dir.display(), error));
    let mut scenes = entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter_map(|path| {
            let name = path
                .file_name()?
                .to_str()?
                .strip_suffix(".scene.json")?
                .to_string();
            Some((name, path))
        })
        .collect::<Vec<_>>();
    scenes.sort_by(|left, right| left.0.cmp(&right.0));
    scenes
}

fn ensure_params(
    params: &serde_json::Map<String, Value>,
    allowed: &[&str],
    context: &str,
) {
    for key in params.keys() {
        if !allowed.contains(&key.as_str()) {
            panic!(
                "{context}: unknown params.{key}; allowed: {}",
                allowed.join(", ")
            );
        }
    }
}

fn read_color(params: &serde_json::Map<String, Value>, key: &str, context: &str) -> [f32; 4] {
    let value = params
        .get(key)
        .unwrap_or_else(|| panic!("{context}: missing params.{key}"));
    let components = value
        .as_array()
        .unwrap_or_else(|| panic!("{context}: params.{key} must be an array"));
    if components.len() != 3 && components.len() != 4 {
        panic!("{context}: params.{key} must have 3 or 4 components");
    }
    let mut color = [1.0_f32; 4];
    for (index, component) in components.iter().enumerate() {
        let number = component
            .as_f64()
            .unwrap_or_else(|| panic!("{context}: params.{key}[{index}] must be a number"))
            as f32;
        if !number.is_finite() || !(0.0..=1.0).contains(&number) {
            panic!("{context}: params.{key}[{index}] must be within 0..=1");
        }
        color[index] = number;
    }
    color
}

fn read_number(
    params: &serde_json::Map<String, Value>,
    key: &str,
    context: &str,
    min: f32,
    max: f32,
) -> f32 {
    let number = params
        .get(key)
        .unwrap_or_else(|| panic!("{context}: missing params.{key}"))
        .as_f64()
        .unwrap_or_else(|| panic!("{context}: params.{key} must be a number"))
        as f32;
    if !number.is_finite() || number < min || number > max {
        panic!("{context}: params.{key} must be within {min}..={max}");
    }
    number
}

fn glsl_float(value: f32) -> String {
    format!("{value:.6}")
}

fn vec4_literal(color: [f32; 4]) -> String {
    format!(
        "vec4({}, {}, {}, {})",
        glsl_float(color[0]),
        glsl_float(color[1]),
        glsl_float(color[2]),
        glsl_float(color[3])
    )
}

fn rust_path_literal(path: &Path) -> String {
    path.to_string_lossy()
        .replace('\\', "/")
        .replace('"', "\\\"")
}

fn find_qsb() -> Option<PathBuf> {
    if let Some(configured) = std::env::var_os("QSB") {
        let path = PathBuf::from(configured);
        if command_is_available(&path) {
            return Some(path);
        }
        panic!(
            "QSB points to an unavailable executable: {}",
            path.display()
        );
    }

    [
        PathBuf::from("qsb"),
        PathBuf::from("qsb6"),
        PathBuf::from("/usr/lib/qt6/bin/qsb"),
        PathBuf::from("/usr/lib64/qt6/bin/qsb"),
        PathBuf::from("/usr/lib/x86_64-linux-gnu/qt6/bin/qsb"),
    ]
    .into_iter()
    .find(|candidate| command_is_available(candidate))
}

fn command_is_available(command: &Path) -> bool {
    Command::new(command)
        .arg("--version")
        .output()
        .map(|output| output.status.success())
        .unwrap_or(false)
}

fn generate_linux_shader_assets(
    compiled_dir: &Path,
    shader_name: &str,
    core: &str,
    qsb: &Path,
) -> LinuxShaderAssets {
    let gnome_glsl = compiled_dir.join(format!("{shader_name}.gnome.glsl"));
    let gnome_source = format!("{SHADER_UNIFORMS_SOURCE}\n{core}\n");
    fs::write(&gnome_glsl, gnome_source)
        .unwrap_or_else(|error| panic!("failed to write {}: {}", gnome_glsl.display(), error));

    let plasma_vertex = compiled_dir.join(format!("{shader_name}.plasma.vert"));
    let plasma_fragment = compiled_dir.join(format!("{shader_name}.plasma.frag"));
    let plasma_vertex_qsb = compiled_dir.join(format!("{shader_name}.plasma.vert.qsb"));
    let plasma_fragment_qsb = compiled_dir.join(format!("{shader_name}.plasma.frag.qsb"));

    let vertex_source = r#"#version 440
layout(location = 0) in vec4 qt_Vertex;
layout(location = 1) in vec2 qt_MultiTexCoord0;
layout(location = 0) out vec2 aura_uv;
layout(std140, binding = 0) uniform NvdeskQtUniforms {
    mat4 qt_Matrix;
    float qt_Opacity;
    float aura_time_seconds;
    float aura_frame_index;
    float aura_mouse_enabled;
    float aura_padding;
    vec4 aura_resolution;
    vec4 aura_mouse;
    vec4 aura_origin;
    float aura_color_space_srgb;
};
void main() {
    aura_uv = qt_MultiTexCoord0;
    gl_Position = qt_Matrix * qt_Vertex;
}
"#;
    let fragment_source = format!(
        r#"#version 440
layout(location = 0) in vec2 aura_uv;
layout(location = 0) out vec4 aura_output;
layout(std140, binding = 0) uniform NvdeskQtUniforms {{
    mat4 qt_Matrix;
    float qt_Opacity;
    float aura_time_seconds;
    float aura_frame_index;
    float aura_mouse_enabled;
    float aura_padding;
    vec4 aura_resolution;
    vec4 aura_mouse;
    vec4 aura_origin;
    float aura_color_space_srgb;
}};
{SHADER_UNIFORMS_SOURCE}
{core}
vec3 aura_linear_to_srgb(vec3 value) {{
    vec3 low = value * 12.92;
    vec3 high = 1.055 * pow(max(value, vec3(0.0)), vec3(1.0 / 2.4)) - vec3(0.055);
    return vec3(
        value.r <= 0.0031308 ? low.r : high.r,
        value.g <= 0.0031308 ? low.g : high.g,
        value.b <= 0.0031308 ? low.b : high.b
    );
}}
void main() {{
    NvdeskUniforms uniforms = NvdeskUniforms(
        aura_time_seconds,
        max(aura_frame_index, 0.0),
        max(aura_mouse_enabled, 0.0),
        max(aura_padding, 0.0),
        aura_resolution,
        aura_mouse
    );
    vec2 frag_coord = aura_origin.xy + floor(aura_uv * max(aura_origin.zw, vec2(1.0))) + vec2(0.5);
    vec4 result = aura_main(frag_coord, uniforms);
    if (aura_color_space_srgb > 0.5)
        result.rgb = aura_linear_to_srgb(result.rgb);
    aura_output = result * qt_Opacity;
}}
"#
    );
    fs::write(&plasma_vertex, vertex_source)
        .unwrap_or_else(|error| panic!("failed to write {}: {}", plasma_vertex.display(), error));
    fs::write(&plasma_fragment, fragment_source)
        .unwrap_or_else(|error| panic!("failed to write {}: {}", plasma_fragment.display(), error));

    run_qsb(qsb, &plasma_vertex, &plasma_vertex_qsb);
    run_qsb(qsb, &plasma_fragment, &plasma_fragment_qsb);

    LinuxShaderAssets {
        gnome_glsl,
        plasma_vertex_qsb,
        plasma_fragment_qsb,
    }
}

fn run_qsb(qsb: &Path, source: &Path, output: &Path) {
    let result = Command::new(qsb)
        .arg("-o")
        .arg(output)
        .arg(source)
        .output()
        .unwrap_or_else(|error| panic!("failed to run {}: {}", qsb.display(), error));
    if !result.status.success() {
        panic!(
            "qsb failed for {}\nstdout:\n{}\nstderr:\n{}",
            source.display(),
            String::from_utf8_lossy(&result.stdout).trim(),
            String::from_utf8_lossy(&result.stderr).trim()
        );
    }
    match fs::metadata(output) {
        Ok(metadata) if metadata.is_file() && metadata.len() > 0 => {}
        Ok(_) => panic!(
            "qsb produced an empty or invalid file at {}",
            output.display()
        ),
        Err(error) => panic!("qsb did not produce {}: {error}", output.display()),
    }
}

fn emit_version_metadata(manifest_dir: &Path) {
    let git_commit = run_git(&["rev-parse", "--short", "HEAD"]).unwrap_or_default();
    let git_branch = run_git(&["rev-parse", "--abbrev-ref", "HEAD"]).unwrap_or_default();

    let build_date = std::env::var("NVDESK_BUILD_DATE")
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(current_unix_timestamp);

    let version_prerelease = std::env::var("NVDESK_VERSION_PRERELEASE").unwrap_or_default();
    let version_metadata = std::env::var("NVDESK_VERSION_METADATA").unwrap_or_default();
    let publisher = read_publisher_from_nuspec(manifest_dir);

    println!("cargo:rustc-env=NVDESK_GIT_COMMIT={git_commit}");
    println!("cargo:rustc-env=NVDESK_GIT_BRANCH={git_branch}");
    println!("cargo:rustc-env=NVDESK_BUILD_DATE={build_date}");
    println!("cargo:rustc-env=NVDESK_VERSION_PRERELEASE={version_prerelease}");
    println!("cargo:rustc-env=NVDESK_VERSION_METADATA={version_metadata}");
    println!("cargo:rustc-env=NVDESK_PUBLISHER={publisher}");
}

fn read_publisher_from_nuspec(manifest_dir: &Path) -> String {
    let nuspec_path = manifest_dir
        .join("..").join("..").join("packaging")
        .join("windows")
        .join("squirrel")
        .join("nvdesk.nuspec");
    println!("cargo:rerun-if-changed={}", nuspec_path.display());

    let nuspec_contents = fs::read_to_string(&nuspec_path).unwrap_or_else(|error| {
        panic!(
            "failed to read nuspec metadata {}: {}",
            nuspec_path.display(),
            error
        )
    });

    extract_xml_element(&nuspec_contents, "authors")
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| {
            panic!(
                "missing non-empty <authors> value in {}",
                nuspec_path.display()
            )
        })
        .to_string()
}

fn extract_xml_element<'a>(text: &'a str, tag: &str) -> Option<&'a str> {
    let start_tag = format!("<{tag}>");
    let end_tag = format!("</{tag}>");

    let start_index = text.find(&start_tag)? + start_tag.len();
    let end_index = text[start_index..].find(&end_tag)? + start_index;
    Some(&text[start_index..end_index])
}

fn run_git(args: &[&str]) -> Option<String> {
    let output = Command::new("git").args(args).output().ok()?;
    if !output.status.success() {
        return None;
    }

    let text = String::from_utf8(output.stdout).ok()?;
    let trimmed = text.trim();
    if trimmed.is_empty() {
        None
    } else {
        Some(trimmed.to_string())
    }
}

fn current_unix_timestamp() -> String {
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => duration.as_secs().to_string(),
        Err(_) => String::new(),
    }
}
