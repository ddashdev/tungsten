//! Asset taxonomy: formats, kinds, extension mapping, `.tmeta` metadata, SVG scale resolution.

use anyhow::{Context, Result};
use rbx_binary::from_reader;
use rbx_xml::from_reader as xml_from_reader;
use serde::Deserialize;
use std::collections::HashMap;
use std::path::{Path, PathBuf};

// Asset types
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageFormat {
    Png,
    Jpg,
    Bmp,
    Tga,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioFormat {
    Mp3,
    Ogg,
    Flac,
    Wav,
    M4a,
}

impl AudioFormat {
    /// Whether Roblox's upload API accepts this format directly.
    /// Roblox accepts MP3, OGG, WAV and FLAC; M4A/AAC sources should be
    /// transcoded to OGG before upload.
    pub fn roblox_supported(&self) -> bool {
        !matches!(self, AudioFormat::M4a)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ModelFormat {
    Fbx,
    GltfJson,
    GltfBinary,
    /// .rbxm / .rbxmx that is NOT an animation
    Roblox,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)]
pub enum AssetKind {
    Image(ImageFormat),
    Audio(AudioFormat),
    Model(ModelFormat),
    Animation,
    /// Raw SVG, must be rasterized before upload.
    Svg,
}

/// An asset that exists on Roblox (for web asset mapping).
/// Used in config to map local paths to existing Roblox asset IDs.
#[derive(Debug, Deserialize, Clone)]
pub struct WebAsset {
    /// The asset ID on Roblox.
    pub id: u64,
}

impl AssetKind {
    /// The string Roblox's asset API expects for `assetType`.
    pub fn api_type(&self) -> &'static str {
        match self {
            AssetKind::Image(_) | AssetKind::Svg => "Image",
            AssetKind::Audio(_) => "Audio",
            AssetKind::Model(_) => "Model",
            AssetKind::Animation => "Animation",
        }
    }

    /// MIME type for the multipart upload.
    /// SVGs are always rasterized to PNG before upload, so they report image/png.
    pub fn mime(&self) -> &'static str {
        match self {
            AssetKind::Image(ImageFormat::Png) | AssetKind::Svg => "image/png",
            AssetKind::Image(ImageFormat::Jpg) => "image/jpeg",
            AssetKind::Image(ImageFormat::Bmp) => "image/bmp",
            AssetKind::Image(ImageFormat::Tga) => "image/tga",

            AssetKind::Audio(AudioFormat::Mp3) => "audio/mpeg",
            AssetKind::Audio(AudioFormat::Ogg) => "audio/ogg",
            AssetKind::Audio(AudioFormat::Flac) => "audio/flac",
            AssetKind::Audio(AudioFormat::Wav) => "audio/wav",
            AssetKind::Audio(AudioFormat::M4a) => "audio/mp4",

            AssetKind::Model(ModelFormat::Fbx) => "model/fbx",
            AssetKind::Model(ModelFormat::GltfJson) => "model/gltf+json",
            AssetKind::Model(ModelFormat::GltfBinary) => "model/gltf-binary",
            AssetKind::Model(ModelFormat::Roblox) | AssetKind::Animation => "model/x-rbxm",
        }
    }

    /// Whether this kind can be packed into a spritesheet.
    /// SVGs can be packed after rasterization.
    pub fn is_packable(&self) -> bool {
        matches!(self, AssetKind::Image(_) | AssetKind::Svg)
    }
}

// Extension to AssetKind

/// Resolve a file extension to an `AssetKind`.
/// Returns `None` for unsupported extensions.
pub fn kind_from_ext(ext: &str) -> Option<AssetKind> {
    match ext.to_ascii_lowercase().as_str() {
        "png" => Some(AssetKind::Image(ImageFormat::Png)),
        "jpg" | "jpeg" => Some(AssetKind::Image(ImageFormat::Jpg)),
        "bmp" => Some(AssetKind::Image(ImageFormat::Bmp)),
        "tga" => Some(AssetKind::Image(ImageFormat::Tga)),
        // SVG is tracked separately so callers can rasterize it explicitly.
        "svg" => Some(AssetKind::Svg),

        "mp3" => Some(AssetKind::Audio(AudioFormat::Mp3)),
        "ogg" => Some(AssetKind::Audio(AudioFormat::Ogg)),
        "flac" => Some(AssetKind::Audio(AudioFormat::Flac)),
        "wav" => Some(AssetKind::Audio(AudioFormat::Wav)),
        "m4a" | "aac" => Some(AssetKind::Audio(AudioFormat::M4a)),

        "fbx" => Some(AssetKind::Model(ModelFormat::Fbx)),
        "gltf" => Some(AssetKind::Model(ModelFormat::GltfJson)),
        "glb" => Some(AssetKind::Model(ModelFormat::GltfBinary)),
        "rbxm" | "rbxmx" => Some(AssetKind::Model(ModelFormat::Roblox)),

        _ => None,
    }
}

/// Returns `true` if this extension is natively supported by Tungsten.
pub fn is_supported_ext(ext: &str) -> bool {
    kind_from_ext(ext).is_some()
}

/// Strip the file extension from a relative path and normalise separators to
/// forward slashes. `"icons/arrow-up.png"` -> `"icons/arrow-up"`.
pub fn stem_name(rel: &str) -> String {
    Path::new(rel)
        .with_extension("")
        .to_string_lossy()
        .replace('\\', "/")
}

/// Represents the format of a Roblox model file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RobloxModelFormat {
    Binary,
    Xml,
}

/// Detects if a Roblox model file (.rbxm / .rbxmx) contains an animation
/// (KeyframeSequence or CurveAnimation).
///
/// Returns `Ok(true)` if the root object is a KeyframeSequence or CurveAnimation,
/// `Ok(false)` if it's a different class, or `Err` if parsing fails.
pub fn is_animation(data: &[u8], format: RobloxModelFormat) -> Result<bool> {
    let root_class = match format {
        RobloxModelFormat::Binary => {
            let dom = from_reader(data).context("Failed to parse binary Roblox model")?;
            let root = dom.root();
            let children = root.children();
            let first_ref = children.first().context("No children found in root")?;
            let first = dom
                .get_by_ref(*first_ref)
                .context("Failed to get first child")?;
            first.class
        }
        RobloxModelFormat::Xml => {
            let dom = xml_from_reader(data, Default::default())
                .context("Failed to parse XML Roblox model")?;
            let root = dom.root();
            let children = root.children();
            let first_ref = children.first().context("No children found in root")?;
            let first = dom
                .get_by_ref(*first_ref)
                .context("Failed to get first child")?;
            first.class
        }
    };

    Ok(root_class == "KeyframeSequence" || root_class == "CurveAnimation")
}

/// Reads a Roblox model file from disk and checks if it's an animation.
pub fn is_animation_file(path: &Path) -> Result<bool> {
    let data = std::fs::read(path).context("Failed to read file")?;
    let format = match path.extension().and_then(|e| e.to_str()) {
        Some("rbxm") => RobloxModelFormat::Binary,
        Some("rbxmx") => RobloxModelFormat::Xml,
        _ => anyhow::bail!("Not a Roblox model file (.rbxm or .rbxmx)"),
    };
    is_animation(&data, format)
}

// Meta files

/// Sidecar suffixes in lookup order. `.tmeta.toml` is the same format under
/// an extension editors recognise as TOML; when both exist, `.tmeta` wins.
const META_SUFFIXES: [&str; 2] = [".tmeta", ".tmeta.toml"];

/// The sidecar for `target` (`<target>.tmeta`, then `<target>.tmeta.toml`),
/// if one exists. `target` is a file (`logo.png`), a stem (`logo`) or a
/// directory (`icons`).
pub fn find_meta_file(target: &Path) -> Option<PathBuf> {
    META_SUFFIXES
        .iter()
        .map(|suffix| {
            let mut path = target.as_os_str().to_owned();
            path.push(suffix);
            PathBuf::from(path)
        })
        .find(|path| path.is_file())
}

/// The target a sidecar file name describes (`icons.tmeta.toml` -> `icons`),
/// or `None` if `name` isn't a sidecar.
pub fn meta_target(name: &str) -> Option<&str> {
    META_SUFFIXES
        .iter()
        .rev()
        .find_map(|suffix| name.strip_suffix(suffix))
        .filter(|target| !target.is_empty() && !target.ends_with('/'))
}

/// Sidecar targets for `asset_path`, most specific first: a file is matched
/// by its full name, then by its stem (`logo.png`, then `logo`); a directory
/// by its own name.
fn meta_targets(asset_path: &Path) -> Vec<PathBuf> {
    if asset_path.is_file() {
        vec![asset_path.to_path_buf(), asset_path.with_extension("")]
    } else {
        vec![asset_path.to_path_buf()]
    }
}

/// Optional per-asset metadata loaded from a `.tmeta` (or `.tmeta.toml`)
/// sidecar file. The file must share the same name or stem as the asset:
/// `sword.png` -> `sword.png.tmeta` or `sword.tmeta`
#[derive(Deserialize, Debug, Default, Clone)]
pub struct AssetMeta {
    /// Overrides the display name sent to Roblox.
    pub name: Option<String>,
    /// Overrides the description sent to Roblox.
    pub description: Option<String>,
    /// Optional override for the asset type sent to Roblox's API.
    /// Mirrors the input-level `type` config field: `"auto"` is treated as
    /// no override, and any other value takes precedence over the input-level
    /// override. For `.rbxm`/`.rbxmx` files, `"animation"` or `"model"` also
    /// pin the kind and skip the DOM parse used to auto-detect animations.
    #[serde(rename = "type")]
    pub asset_type: Option<String>,
    /// Web assets declared by a directory sidecar, keyed by paths relative to
    /// that directory. Merged into the input's `[inputs.<name>.web]`.
    #[serde(default)]
    pub web: HashMap<relative_path::RelativePathBuf, WebAsset>,
    /// Directory sidecars only: `true` packs the images in the directory and
    /// its nested directories into the directory's own spritesheets, `false`
    /// takes them out of an outer directory's or the input's packing.
    pub packable: Option<bool>,
    /// The display name the directories above the asset give it. Filled in
    /// by [`Self::load_for_asset`], never read from the sidecar.
    #[serde(skip)]
    directory_name: Option<String>,
}

impl AssetMeta {
    /// Try to load the sidecar next to `asset_path`.
    /// For files, first tries `name.format.tmeta` (e.g., `image.png.tmeta`),
    /// then falls back to `name.tmeta` (e.g., `image.tmeta`).
    /// For directories, uses `name.tmeta` (e.g., `icons.tmeta`).
    /// Each step also accepts the `.tmeta.toml` form (e.g., `image.png.tmeta.toml`).
    /// Returns `Default::default()` (all `None`) if no sidecar exists.
    pub fn load_for(asset_path: &Path) -> Result<Self> {
        match meta_targets(asset_path)
            .iter()
            .find_map(|target| find_meta_file(target))
        {
            Some(meta_path) => Self::load_file(&meta_path),
            None => Ok(Self::default()),
        }
    }

    /// [`Self::load_for`], plus what the directory sidecars between the asset
    /// and the input's `base_path` (inclusive) decide for it: `type` when the
    /// asset's own sidecar doesn't set one, and the display name used when it
    /// doesn't set `name`. A nearer `type = "auto"` stops the search, so it
    /// resets an outer directory's type.
    pub fn load_for_asset(asset_path: &Path, base_path: &str) -> Result<Self> {
        let mut meta = Self::load_for(asset_path)?;
        let directories = DirectoryMeta::for_directory(
            asset_path.parent().unwrap_or_else(|| Path::new("")),
            base_path,
        );
        if meta.asset_type.is_none() {
            meta.asset_type = directories.asset_type.clone();
        }
        let leaf = asset_path
            .file_stem()
            .map(|stem| stem.to_string_lossy())
            .unwrap_or_default();
        meta.directory_name = directories.display_name(&leaf);
        Ok(meta)
    }

    /// Parse a specific sidecar file.
    pub fn load_file(meta_path: &Path) -> Result<Self> {
        let contents = std::fs::read_to_string(meta_path)
            .with_context(|| format!("Failed to read \"{}\"", meta_path.display()))?;

        toml::from_str(&contents)
            .with_context(|| format!("Failed to parse \"{}\"", meta_path.display()))
    }

    /// Final display name: the asset's own `name`, then the one a renamed
    /// directory above it gives it, then `fallback`.
    pub fn resolve_name<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.name
            .as_deref()
            .or(self.directory_name.as_deref())
            .unwrap_or(fallback)
    }

    /// Final description
    pub fn resolve_description<'a>(&'a self, fallback: &'a str) -> &'a str {
        self.description.as_deref().unwrap_or(fallback)
    }

    /// Final API asset type override. `None` means derive it from the asset
    /// kind; `"auto"` is treated as `None`.
    ///
    /// `"animation"` and `"model"` are kind pins (see [`Self::pinned_model_kind`])
    /// rather than API types, so they are not forwarded as an override — the
    /// pinned kind already yields the correct `"Model"` API type.
    pub fn resolve_asset_type(&self) -> Option<&str> {
        match self.asset_type.as_deref() {
            Some(s)
                if s.eq_ignore_ascii_case("auto")
                    || s.eq_ignore_ascii_case("animation")
                    || s.eq_ignore_ascii_case("model") =>
            {
                None
            }
            Some(s) => Some(s),
            None => None,
        }
    }

    /// The pinned kind for a `.rbxm`/`.rbxmx` file when `type` is
    /// `"animation"` or `"model"`. `None` means unpinned — fall back to DOM
    /// auto-detection.
    pub fn pinned_model_kind(&self) -> Option<AssetKind> {
        match self.asset_type.as_deref() {
            Some(s) if s.eq_ignore_ascii_case("animation") => Some(AssetKind::Animation),
            Some(s) if s.eq_ignore_ascii_case("model") => {
                Some(AssetKind::Model(ModelFormat::Roblox))
            }
            _ => None,
        }
    }
}

/// What the directory sidecars above an asset decide for it. Each field comes
/// from the nearest directory that sets it, from the asset's own directory up
/// to and including the input's base (whose sidecar sits beside it).
/// Unreadable sidecars are skipped; web asset collection already warns about
/// them.
#[derive(Debug, Default, Clone, PartialEq)]
pub struct DirectoryMeta {
    pub asset_type: Option<String>,
    /// The nearest renamed directory's `name` followed by the directories
    /// between it and the asset (`Icons/Shop`). Empty when that `name` is
    /// empty and the asset sits directly in the directory.
    pub name_prefix: Option<String>,
    /// The nearest directory that sets `packable`, and its value.
    pub packable: Option<(PathBuf, bool)>,
}

impl DirectoryMeta {
    pub fn for_directory(dir: &Path, base_path: &str) -> Self {
        let base = Path::new(base_path);
        let mut found = Self::default();
        let mut below: Vec<String> = Vec::new();

        for current in dir.ancestors() {
            if current.as_os_str().is_empty() || !current.starts_with(base) {
                break;
            }
            if let Some(meta) =
                find_meta_file(current).and_then(|meta_path| AssetMeta::load_file(&meta_path).ok())
            {
                if found.asset_type.is_none() {
                    found.asset_type = meta.asset_type;
                }
                if found.name_prefix.is_none()
                    && let Some(name) = meta.name
                {
                    let parts: Vec<&str> = std::iter::once(name.as_str())
                        .filter(|name| !name.is_empty())
                        .chain(below.iter().rev().map(String::as_str))
                        .collect();
                    found.name_prefix = Some(parts.join("/"));
                }
                if found.packable.is_none()
                    && let Some(packable) = meta.packable
                {
                    found.packable = Some((current.to_path_buf(), packable));
                }
            }
            if current == base {
                break;
            }
            match current.file_name() {
                Some(segment) => below.push(segment.to_string_lossy().into_owned()),
                None => break,
            }
        }

        found
    }

    /// `leaf` under the nearest renamed directory, or `None` when no
    /// directory above it sets `name`.
    pub fn display_name(&self, leaf: &str) -> Option<String> {
        self.name_prefix.as_ref().map(|prefix| {
            if prefix.is_empty() {
                leaf.to_string()
            } else {
                format!("{prefix}/{leaf}")
            }
        })
    }
}

/// [`DirectoryMeta::display_name`] for an asset known only by its `name`: its
/// path relative to the input's `base_path`, without the extension.
pub fn directory_display_name(name: &str, base_path: &str) -> Option<String> {
    let path = Path::new(base_path).join(name);
    let leaf = path.file_name()?.to_string_lossy().into_owned();
    DirectoryMeta::for_directory(path.parent()?, base_path).display_name(&leaf)
}

// SVG scale resolution from `.tmeta` sidecars

/// Minimum SVG rasterization scale.
const MIN_SVG_SCALE: f32 = 0.01;

/// Memoization cache for `.tmeta` `svg_scale` lookups, so a directory's meta
/// file is read once per sync instead of once per SVG.
pub type SvgScaleCache = std::sync::Mutex<HashMap<PathBuf, Option<f32>>>;

/// Create an empty `SvgScaleCache`.
pub fn new_svg_scale_cache() -> SvgScaleCache {
    SvgScaleCache::new(HashMap::new())
}

/// The effective SVG rasterization scale for `file_path`, walking from the file
/// up to (and including) the input's `base_path`. The nearest ancestor with an
/// `svg_scale` in its `.tmeta` wins; otherwise the input's configured scale (or
/// `1.0`) is used. Clamped to a minimum of [`MIN_SVG_SCALE`].
pub fn effective_svg_scale_for_path(
    file_path: &Path,
    base_path: &str,
    configured_scale: Option<f32>,
    cache: &SvgScaleCache,
) -> f32 {
    let base = Path::new(base_path);
    for anc in file_path.ancestors() {
        if !anc.starts_with(base) {
            break;
        }
        if let Some(scale) = svg_scale_from_tmeta(anc, cache) {
            return scale.max(MIN_SVG_SCALE);
        }
        if anc == base {
            break;
        }
    }
    configured_scale.unwrap_or(1.0).max(MIN_SVG_SCALE)
}

fn svg_scale_from_tmeta(item: &Path, cache: &SvgScaleCache) -> Option<f32> {
    fn read_cached(path: &Path, cache: &SvgScaleCache) -> Option<f32> {
        let mut guard = cache.lock().unwrap();
        if let Some(&v) = guard.get(path) {
            return v;
        }
        let v = try_read_tmeta_svg_scale(path);
        guard.insert(path.to_path_buf(), v);
        v
    }

    meta_targets(item)
        .iter()
        .filter_map(|target| find_meta_file(target))
        .find_map(|meta_path| read_cached(&meta_path, cache))
}

/// Read `svg_scale` from a single `.tmeta` file, or `None` if absent/unreadable.
fn try_read_tmeta_svg_scale(path: &Path) -> Option<f32> {
    std::fs::read_to_string(path).ok().and_then(|contents| {
        let map: toml::Value = toml::from_str(&contents).ok()?;
        match map.get("svg_scale") {
            Some(toml::Value::Float(v)) => Some(*v as f32),
            Some(toml::Value::Integer(v)) => Some(*v as f32),
            _ => None,
        }
    })
}

// Tests

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kind_from_ext_images() {
        assert_eq!(
            kind_from_ext("png"),
            Some(AssetKind::Image(ImageFormat::Png))
        );
        assert_eq!(
            kind_from_ext("jpg"),
            Some(AssetKind::Image(ImageFormat::Jpg))
        );
        assert_eq!(
            kind_from_ext("jpeg"),
            Some(AssetKind::Image(ImageFormat::Jpg))
        );
        assert_eq!(
            kind_from_ext("PNG"),
            Some(AssetKind::Image(ImageFormat::Png))
        );
    }

    #[test]
    fn test_kind_from_ext_svg() {
        assert_eq!(kind_from_ext("svg"), Some(AssetKind::Svg));
        assert_eq!(kind_from_ext("SVG"), Some(AssetKind::Svg));
    }

    #[test]
    fn test_kind_from_ext_audio() {
        assert_eq!(
            kind_from_ext("mp3"),
            Some(AssetKind::Audio(AudioFormat::Mp3))
        );
        assert_eq!(
            kind_from_ext("wav"),
            Some(AssetKind::Audio(AudioFormat::Wav))
        );
        assert_eq!(
            kind_from_ext("m4a"),
            Some(AssetKind::Audio(AudioFormat::M4a))
        );
        assert_eq!(
            kind_from_ext("aac"),
            Some(AssetKind::Audio(AudioFormat::M4a))
        );
    }

    #[test]
    fn test_roblox_supported_audio_formats() {
        // Roblox accepts MP3, OGG, WAV and FLAC directly; only M4A/AAC is
        // reliably rejected and should be transcoded to OGG.
        assert!(AudioFormat::Mp3.roblox_supported());
        assert!(AudioFormat::Ogg.roblox_supported());
        assert!(AudioFormat::Wav.roblox_supported());
        assert!(AudioFormat::Flac.roblox_supported());
        assert!(!AudioFormat::M4a.roblox_supported());
    }

    #[test]
    fn test_kind_from_ext_unknown() {
        assert_eq!(kind_from_ext("txt"), None);
        assert_eq!(kind_from_ext("exe"), None);
    }

    #[test]
    fn test_svg_is_packable() {
        assert!(AssetKind::Svg.is_packable());
    }

    #[test]
    fn animations_upload_as_their_own_api_type() {
        assert_eq!(AssetKind::Animation.api_type(), "Animation");
        assert_eq!(AssetKind::Animation.mime(), "model/x-rbxm");
        assert_eq!(AssetKind::Model(ModelFormat::Roblox).api_type(), "Model");
    }

    #[test]
    fn directory_sidecar_type_reaches_nested_assets() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Animations");
        let left = base.join("Bows").join("Shortbow").join("Left");
        let props = base.join("Props");
        std::fs::create_dir_all(&left).unwrap();
        std::fs::create_dir_all(&props).unwrap();
        for file in [
            left.join("Idle.rbxm"),
            left.join("Shoot.rbxm"),
            props.join("Crate.rbxm"),
        ] {
            std::fs::write(file, b"not a real rbxm").unwrap();
        }
        std::fs::write(
            tmp.path().join("Animations.tmeta.toml"),
            "type = \"animation\"\n",
        )
        .unwrap();
        let base_text = base.to_string_lossy().into_owned();
        let load = |path: PathBuf| AssetMeta::load_for_asset(&path, &base_text).unwrap();

        let idle = load(left.join("Idle.rbxm"));
        assert_eq!(idle.pinned_model_kind(), Some(AssetKind::Animation));
        assert_eq!(idle.name, None, "only `type` is inherited");

        std::fs::write(base.join("Props.tmeta"), "type = \"model\"\n").unwrap();
        assert_eq!(
            load(props.join("Crate.rbxm")).pinned_model_kind(),
            Some(AssetKind::Model(ModelFormat::Roblox)),
            "the nearest directory sidecar wins"
        );

        std::fs::write(left.join("Shoot.rbxm.tmeta"), "type = \"auto\"\n").unwrap();
        assert_eq!(
            load(left.join("Shoot.rbxm")).pinned_model_kind(),
            None,
            "the asset's own sidecar wins over directories"
        );
    }

    /// `Assets/Images/UI/Windows/GenericWindow/TitleBar/CloseButtonOverlay.png`
    /// under the base `Assets/Images`, with one sidecar per `(directory, toml)`.
    fn window_asset(sidecars: &[(&str, &str)]) -> (tempfile::TempDir, PathBuf, String) {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Assets").join("Images");
        let title_bar = base
            .join("UI")
            .join("Windows")
            .join("GenericWindow")
            .join("TitleBar");
        std::fs::create_dir_all(&title_bar).unwrap();
        let asset = title_bar.join("CloseButtonOverlay.png");
        std::fs::write(&asset, b"png").unwrap();
        for (directory, toml) in sidecars {
            let target = if directory.is_empty() {
                base.clone()
            } else {
                base.join(directory)
            };
            std::fs::write(format!("{}.tmeta.toml", target.display()), toml).unwrap();
        }
        let base_text = base.to_string_lossy().into_owned();
        (tmp, asset, base_text)
    }

    const WINDOW_ASSET_NAME: &str = "UI/Windows/GenericWindow/TitleBar/CloseButtonOverlay";

    fn display_name(asset: &Path, base: &str) -> String {
        AssetMeta::load_for_asset(asset, base)
            .unwrap()
            .resolve_name(WINDOW_ASSET_NAME)
            .to_string()
    }

    #[test]
    fn asset_without_renamed_directories_keeps_its_path_name() {
        let (_tmp, asset, base) = window_asset(&[("UI", "type = \"Image\"\n")]);
        assert_eq!(display_name(&asset, &base), WINDOW_ASSET_NAME);
        assert_eq!(directory_display_name(WINDOW_ASSET_NAME, &base), None);
    }

    #[test]
    fn renamed_directory_replaces_the_path_up_to_it() {
        let (_tmp, asset, base) =
            window_asset(&[("UI/Windows/GenericWindow", "name = \"Window\"\n")]);
        assert_eq!(
            display_name(&asset, &base),
            "Window/TitleBar/CloseButtonOverlay"
        );
        assert_eq!(
            directory_display_name(WINDOW_ASSET_NAME, &base).as_deref(),
            Some("Window/TitleBar/CloseButtonOverlay"),
            "assets known only by name resolve the same way"
        );
    }

    #[test]
    fn nearest_renamed_directory_wins() {
        let (_tmp, asset, base) = window_asset(&[
            ("UI", "name = \"Interface\"\n"),
            ("UI/Windows/GenericWindow/TitleBar", "name = \"Bar\"\n"),
        ]);
        assert_eq!(display_name(&asset, &base), "Bar/CloseButtonOverlay");
    }

    #[test]
    fn empty_directory_name_drops_the_path_up_to_it() {
        let (_tmp, asset, base) = window_asset(&[("UI/Windows", "name = \"\"\n")]);
        assert_eq!(
            display_name(&asset, &base),
            "GenericWindow/TitleBar/CloseButtonOverlay"
        );
    }

    #[test]
    fn input_base_sidecar_can_rename_too() {
        let (_tmp, asset, base) = window_asset(&[("", "name = \"Img\"\n")]);
        assert_eq!(
            display_name(&asset, &base),
            format!("Img/{WINDOW_ASSET_NAME}")
        );
    }

    #[test]
    fn asset_sidecar_name_wins_over_directories() {
        let (_tmp, asset, base) = window_asset(&[("UI", "name = \"Interface\"\n")]);
        std::fs::write(
            format!("{}.tmeta", asset.display()),
            "name = \"Close Overlay\"\n",
        )
        .unwrap();
        assert_eq!(display_name(&asset, &base), "Close Overlay");
    }

    #[test]
    fn nearest_directory_decides_packing() {
        let (_tmp, asset, base) = window_asset(&[
            ("UI", "packable = true\n"),
            ("UI/Windows/GenericWindow", "packable = false\n"),
        ]);
        let base_path = Path::new(&base);

        let title_bar = DirectoryMeta::for_directory(asset.parent().unwrap(), &base);
        assert_eq!(
            title_bar.packable,
            Some((
                base_path.join("UI").join("Windows").join("GenericWindow"),
                false
            ))
        );
        let windows = DirectoryMeta::for_directory(&base_path.join("UI").join("Windows"), &base);
        assert_eq!(windows.packable, Some((base_path.join("UI"), true)));
        assert_eq!(
            DirectoryMeta::for_directory(base_path, &base).packable,
            None
        );
    }

    #[test]
    fn directory_sidecar_type_stops_at_the_input_base() {
        let tmp = tempfile::tempdir().unwrap();
        let base = tmp.path().join("Assets").join("Models");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join("Crate.rbxm"), b"not a real rbxm").unwrap();
        std::fs::write(tmp.path().join("Assets.tmeta"), "type = \"animation\"\n").unwrap();

        let meta =
            AssetMeta::load_for_asset(&base.join("Crate.rbxm"), &base.to_string_lossy()).unwrap();
        assert_eq!(meta.pinned_model_kind(), None);
    }

    #[test]
    fn test_svg_api_type_and_mime() {
        assert_eq!(AssetKind::Svg.api_type(), "Image");
        assert_eq!(AssetKind::Image(ImageFormat::Png).api_type(), "Image");
        assert_eq!(AssetKind::Svg.mime(), "image/png");
    }

    #[test]
    fn test_mime_types() {
        assert_eq!(AssetKind::Image(ImageFormat::Png).mime(), "image/png");
        assert_eq!(AssetKind::Audio(AudioFormat::Mp3).mime(), "audio/mpeg");
        assert_eq!(AssetKind::Audio(AudioFormat::M4a).mime(), "audio/mp4");
        assert_eq!(AssetKind::Model(ModelFormat::Fbx).mime(), "model/fbx");
    }

    #[test]
    fn test_asset_meta_defaults() {
        let meta = AssetMeta::default();
        assert_eq!(meta.resolve_name("fallback"), "fallback");
        assert_eq!(meta.resolve_description("desc"), "desc");
        assert_eq!(meta.resolve_asset_type(), None);
    }

    #[test]
    fn test_resolve_asset_type_treats_auto_as_none() {
        let meta = AssetMeta {
            asset_type: Some("auto".to_string()),
            ..Default::default()
        };
        assert_eq!(meta.resolve_asset_type(), None);

        // Casing of the sentinel does not matter.
        let meta = AssetMeta {
            asset_type: Some("Auto".to_string()),
            ..Default::default()
        };
        assert_eq!(meta.resolve_asset_type(), None);

        // Any other value is passed through verbatim.
        let meta = AssetMeta {
            asset_type: Some("Decal".to_string()),
            ..Default::default()
        };
        assert_eq!(meta.resolve_asset_type(), Some("Decal"));
    }

    #[test]
    fn test_meta_file_parses_type_field() {
        use std::fs::File;
        use std::io::Write;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.png");
        File::create(&file_path).unwrap();

        let meta_path = temp_dir.path().join("test.png.tmeta");
        let mut meta_file = File::create(&meta_path).unwrap();
        writeln!(meta_file, "type = \"Decal\"").unwrap();

        let meta = AssetMeta::load_for(&file_path).unwrap();
        assert_eq!(meta.resolve_asset_type(), Some("Decal"));
    }

    #[test]
    fn test_meta_file_naming_priority() {
        use std::fs::File;
        use std::io::Write;
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let file_path = temp_dir.path().join("test.png");

        // Create an empty file
        File::create(&file_path).unwrap();

        // Test 1: Specific format takes priority (.format.tmeta)
        let specific_meta_path = temp_dir.path().join("test.png.tmeta");
        let mut specific_file = File::create(&specific_meta_path).unwrap();
        writeln!(specific_file, "name = \"Specific Format Name\"").unwrap();
        writeln!(
            specific_file,
            "description = \"Specific format description\""
        )
        .unwrap();

        let meta = AssetMeta::load_for(&file_path).unwrap();
        assert_eq!(meta.name.as_deref(), Some("Specific Format Name"));
        assert_eq!(
            meta.description.as_deref(),
            Some("Specific format description")
        );

        // Test 2: Fall back to general .tmeta when specific doesn't exist
        std::fs::remove_file(&specific_meta_path).unwrap();
        let general_meta_path = temp_dir.path().join("test.tmeta");
        let mut general_file = File::create(&general_meta_path).unwrap();
        writeln!(general_file, "name = \"General Meta Name\"").unwrap();
        writeln!(general_file, "description = \"General meta description\"").unwrap();

        let meta = AssetMeta::load_for(&file_path).unwrap();
        assert_eq!(meta.name.as_deref(), Some("General Meta Name"));
        assert_eq!(
            meta.description.as_deref(),
            Some("General meta description")
        );

        // Test 3: Directory meta files use name.tmeta
        let dir_path = temp_dir.path().join("assets");
        std::fs::create_dir(&dir_path).unwrap();
        let dir_meta_path = temp_dir.path().join("assets.tmeta");
        let mut dir_meta_file = File::create(&dir_meta_path).unwrap();
        writeln!(dir_meta_file, "name = \"Assets Folder\"").unwrap();
        writeln!(dir_meta_file, "description = \"Folder description\"").unwrap();

        let dir_meta = AssetMeta::load_for(&dir_path).unwrap();
        assert_eq!(dir_meta.name.as_deref(), Some("Assets Folder"));
        assert_eq!(dir_meta.description.as_deref(), Some("Folder description"));

        // Test 4: No meta files returns defaults
        std::fs::remove_file(&general_meta_path).unwrap();
        std::fs::remove_file(&dir_meta_path).unwrap();
        let default_meta = AssetMeta::load_for(&file_path).unwrap();
        assert_eq!(default_meta.name, None);
        assert_eq!(default_meta.description, None);
    }

    #[test]
    fn test_meta_file_toml_extension() {
        use tempfile::TempDir;

        let temp_dir = TempDir::new().unwrap();
        let dir = temp_dir.path();
        let file_path = dir.join("logo.png");
        std::fs::write(&file_path, b"").unwrap();
        let folder = dir.join("v1.2");
        std::fs::create_dir(&folder).unwrap();

        std::fs::write(dir.join("logo.png.tmeta.toml"), "name = \"Specific\"").unwrap();
        std::fs::write(dir.join("logo.tmeta"), "name = \"Stem\"").unwrap();
        assert_eq!(
            AssetMeta::load_for(&file_path).unwrap().name.as_deref(),
            Some("Specific"),
            "a full-name .tmeta.toml beats a stem .tmeta"
        );

        std::fs::write(dir.join("logo.png.tmeta"), "name = \"Plain\"").unwrap();
        assert_eq!(
            AssetMeta::load_for(&file_path).unwrap().name.as_deref(),
            Some("Plain"),
            ".tmeta wins over .tmeta.toml for the same target"
        );

        std::fs::remove_file(dir.join("logo.png.tmeta")).unwrap();
        std::fs::remove_file(dir.join("logo.png.tmeta.toml")).unwrap();
        std::fs::remove_file(dir.join("logo.tmeta")).unwrap();
        std::fs::write(dir.join("logo.tmeta.toml"), "name = \"StemToml\"").unwrap();
        assert_eq!(
            AssetMeta::load_for(&file_path).unwrap().name.as_deref(),
            Some("StemToml")
        );

        std::fs::write(
            dir.join("v1.2.tmeta.toml"),
            "name = \"Folder\"\nsvg_scale = 3.0",
        )
        .unwrap();
        assert_eq!(
            AssetMeta::load_for(&folder).unwrap().name.as_deref(),
            Some("Folder"),
            "directory names containing dots keep their full name"
        );

        let svg = folder.join("icon.svg");
        std::fs::write(&svg, b"").unwrap();
        let scale =
            effective_svg_scale_for_path(&svg, dir.to_str().unwrap(), None, &new_svg_scale_cache());
        assert_eq!(scale, 3.0);
    }
}
