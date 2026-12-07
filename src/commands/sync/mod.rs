//! `tungsten sync` — collects inputs, routes them to pack/individual/raw processors, dispatches uploads.

pub mod codegen_write;
pub mod dispatch;
pub mod dpi;
pub mod dpi_groups;
pub mod individual;
pub mod packed;
pub mod paths;
pub mod raw;

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, bail};

use crate::api::sync::debug::DebugSync;
use crate::api::sync::roblox::{Creator, GroupCreator, UserCreator};
use crate::api::sync::studio::StudioSync;
use crate::api::upload::RobloxClient;
use crate::core::assets::asset::{self, AssetMeta, stem_name};
use crate::core::assets::img::pack;
use crate::core::postsync::codegen::parse_dpi_suffix;
use crate::core::postsync::lockfile::Lockfile;
use crate::log;
use crate::utils::config::{Config, InputConfig};
use crate::utils::env::resolve_api_key;
use crate::utils::logger::{clear_progress_line, progress};

use codegen_write::{seed_web_assets, source_extensions, write_codegen};
use dispatch::{ResolvedCodegen, SyncContext};
use individual::process_individual;
use packed::process_packed;
use paths::{collect_paths, collect_web_assets, glob_base, group_packed_images, load_input_meta};
use raw::process_raw;

// Target

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Target {
    /// Upload to Roblox Open Cloud API.
    Cloud,
    /// Copy assets into Roblox Studio's content folder for live preview.
    Studio,
    /// Copy assets into `.tungsten_debug/` for local inspection.
    Debug,
}

/// Resolves the asset type override for upload.
/// Returns `None` to infer from file kind, `Some(type)` for explicit override.
fn resolve_asset_type_override(asset_type: Option<&str>) -> Option<&str> {
    match asset_type {
        Some(s) if s.eq_ignore_ascii_case("auto") => None,
        Some(s) => Some(s),
        None => None,
    }
}

/// The input's uniform-cell packing options, or `None` for bin-packing.
fn resolve_uniform_options(input: &InputConfig) -> Result<Option<pack::UniformOptions>> {
    if !input.resolved_uniform_cells() {
        return Ok(None);
    }
    Ok(Some(pack::UniformOptions {
        cell_size: input.cell_size.map(|c| c.dims()),
        fit: pack::CellFit::parse(input.resolved_cell_fit())?,
    }))
}

fn split_svg_paths(paths: Vec<PathBuf>) -> (Vec<PathBuf>, Vec<PathBuf>) {
    paths.into_iter().partition(|p| {
        p.extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("svg"))
    })
}

/// The name a pack group's spritesheets are numbered under (`<base>_001`):
/// the root directory's own `name`, else `tungsten_<input>` for the input's
/// base directory and the directory's display path for any other.
fn sheet_base_name(root: &Path, base_path: &str, input_name: &str, meta: &AssetMeta) -> String {
    if let Some(name) = meta.name.as_deref().filter(|name| !name.is_empty()) {
        return name.to_string();
    }
    if root == Path::new(base_path) {
        return format!("tungsten_{}", input_name);
    }
    let relative = paths::relative_path(root, base_path);
    asset::directory_display_name(&relative, base_path).unwrap_or(relative)
}

/// Decodes one pack group's images: SVGs are rasterized, rasters opened.
async fn load_pack_images(
    paths: Vec<PathBuf>,
    base_path: &str,
    svg_scale: Option<f32>,
    input_name: &str,
) -> Result<Vec<pack::InputImage>> {
    let (svg_paths, raster_paths) = split_svg_paths(paths);

    // Rasterize SVGs in parallel (offloaded to blocking pool).
    let svg_images: Vec<pack::InputImage> = {
        let base = base_path.to_string();
        // Shared `.tmeta` read cache so each directory's metadata file is
        // parsed once instead of once per SVG.
        let svg_scale_cache = std::sync::Arc::new(asset::new_svg_scale_cache());

        tokio::task::spawn_blocking(move || {
            use rayon::prelude::*;
            let svg_total = svg_paths.len();
            let counter = std::sync::atomic::AtomicUsize::new(0);
            svg_paths
                .par_iter()
                .filter_map(|path| {
                    let data = std::fs::read(path).ok()?;
                    let rel = path.strip_prefix(&base).unwrap_or(path).to_string_lossy();
                    let name = stem_name(&rel);
                    // Compute effective SVG scale (reads .tmeta files)
                    let dpi_factor = parse_dpi_suffix(&name).unwrap_or(1) as f32;
                    let scale = asset::effective_svg_scale_for_path(
                        path,
                        &base,
                        svg_scale,
                        &svg_scale_cache,
                    ) * dpi_factor;
                    // Rasterize straight to RGBA, skipping a PNG roundtrip.
                    let image = crate::core::assets::img::convert::svg_to_rgba(&data, scale)
                        .map_err(|e| {
                            clear_progress_line();
                            log!(warn, "Failed to rasterize \"{}\": {}", path.display(), e);
                            e
                        })
                        .ok()?;
                    let done = counter.fetch_add(1, std::sync::atomic::Ordering::Relaxed) + 1;
                    progress("Rasterizing", done, svg_total, &name);
                    Some(pack::InputImage {
                        name: name.to_string(),
                        image,
                        source_hash: crate::core::postsync::lockfile::hash_bytes(&data),
                    })
                })
                .collect()
        })
        .await
        .expect("spawn_blocking panicked")
    };
    crate::utils::trace::mark(&format!(
        "svg rasterized for input \"{}\" ({} images)",
        input_name,
        svg_images.len()
    ));

    let base_path_owned = base_path.to_string();
    let mut images =
        tokio::task::spawn_blocking(move || pack::load_images(raster_paths, &base_path_owned))
            .await
            .expect("spawn_blocking panicked")?;
    images.extend(svg_images);
    Ok(images)
}

// Entry point

pub async fn run(
    config: &Config,
    api_key: Option<&str>,
    target: Target,
    dry_run: bool,
) -> Result<()> {
    let api_key = resolve_api_key(api_key);
    crate::utils::trace::mark("api key resolved");
    let mut total_errors: u32 = 0;
    let max_concurrent_uploads = config.max_concurrent_uploads;

    log!(
        debug,
        "Sync target: {:?}, dry_run={}, max_concurrent_uploads={}",
        target,
        dry_run,
        max_concurrent_uploads
    );

    let mut lockfile = Lockfile::load().context("Failed to load lockfile")?;
    crate::utils::trace::mark("lockfile loaded");

    if dry_run {
        log!(info, "Dry run — no uploads or file copies will occur");
    }

    // Web-only inputs upload nothing, so they don't need an API key.
    let needs_client = target == Target::Cloud
        && !dry_run
        && config.inputs.values().any(|input| {
            collect_paths(&input.path)
                .map(|p| !p.is_empty())
                .unwrap_or(true)
        });

    let client: Option<Arc<RobloxClient>> = if needs_client {
        let key = api_key.as_deref().ok_or_else(|| {
            anyhow::anyhow!(
                "No API key provided\n  \
                 Provide one via --api-key, .env (TUNGSTEN_API_KEY=...), \
                 or the TUNGSTEN_GLOBAL_APIKEY environment variable.\n  \
                 Generate a key at https://create.roblox.com/credentials \
                 with \"Assets: Read & Write\" permissions"
            )
        })?;
        Some(Arc::new(RobloxClient::new(
            key.to_string(),
            max_concurrent_uploads,
        )))
    } else {
        None
    };

    let studio_sync: Option<Arc<StudioSync>> = if target == Target::Studio && !dry_run {
        let studio_path = config.studio.as_ref().and_then(|s| s.studio_path.clone());
        let auto_route_version = config
            .studio
            .as_ref()
            .map(|s| s.auto_route_version)
            .unwrap_or(false);
        match StudioSync::new(studio_path, auto_route_version).await {
            Ok(s) => {
                log!(info, "Studio sync folder: {}", s.sync_path().display());
                Some(Arc::new(s))
            }
            Err(e) => {
                log!(error, "Failed to initialise Studio sync: {}", e);
                return Err(e);
            }
        }
    } else {
        None
    };

    let debug_sync: Option<Arc<DebugSync>> = if target == Target::Debug && !dry_run {
        match DebugSync::new() {
            Ok(d) => {
                log!(info, "Debug sync folder: {}", d.sync_path().display());
                Some(Arc::new(d))
            }
            Err(e) => {
                log!(error, "Failed to initialize debug sync: {}", e);
                return Err(e);
            }
        }
    } else {
        None
    };

    let creator = make_creator(config)?;
    crate::utils::trace::mark("target syncers ready");

    // Accumulates every file copied into the Studio folder, across all
    // inputs; stale-file cleanup after the run removes anything not here.
    let mut studio_expected_files = HashSet::new();

    // Global codegen defaults (per-input overrides live on each `InputConfig`).
    let codegen_cfg = config.codegen.as_ref();
    let codegen = ResolvedCodegen {
        style: codegen_cfg
            .map(|c| c.resolved_style().to_string())
            .unwrap_or_else(|| "flat".to_string()),
        strip_extension: codegen_cfg
            .map(|c| c.resolved_strip_extension())
            .unwrap_or(false),
        ts_declaration: codegen_cfg
            .map(|c| c.resolved_ts_declaration())
            .unwrap_or(false),
        strip_whitespace: codegen_cfg
            .map(|c| c.resolved_strip_whitespace())
            .unwrap_or(false),
    };

    for (input_name, input) in &config.inputs {
        log!(section, "SYNCING \"{}\"", input_name);
        log!(debug, "Input \"{}\" path: {}", input_name, input.path);
        let web = collect_web_assets(input).assets;

        let paths = match collect_paths(&input.path) {
            // An input with nothing to sync still rewrites its module, so
            // entries removed since the last sync don't linger in it.
            Ok(p) if p.is_empty() => {
                if web.is_empty() {
                    log!(
                        warn,
                        "No supported files or web assets matched \"{}\" — writing an empty module",
                        input.path
                    );
                } else {
                    log!(
                        info,
                        "No local files matched \"{}\" — generating {} web asset(s)",
                        input.path,
                        web.len()
                    );
                }
                let base_path = glob_base(&input.path);
                let mut ctx = SyncContext::new(
                    input_name,
                    &base_path,
                    &input.output_path,
                    target,
                    dry_run,
                    &creator,
                    &client,
                    &studio_sync,
                    &debug_sync,
                    &mut lockfile,
                    &mut studio_expected_files,
                    max_concurrent_uploads,
                    codegen.clone(),
                    None,
                );
                let mut codegen_entries = Vec::new();
                seed_web_assets(
                    &web,
                    &base_path,
                    codegen.strip_extension,
                    codegen.strip_whitespace,
                    &mut codegen_entries,
                );
                write_codegen(&mut ctx, codegen_entries);
                total_errors += ctx.errors;
                continue;
            }
            Ok(p) => p,
            Err(e) => {
                log!(warn, "Glob error for \"{}\": {}", input_name, e);
                total_errors += 1;
                continue;
            }
        };

        log!(info, "{} file(s) found", paths.len());
        crate::utils::trace::mark(&format!("paths collected for input \"{}\"", input_name));

        let base_path = glob_base(&input.path);
        let source_exts = source_extensions(&paths, &base_path);
        let compress_options = input.resolved_compress_options();
        let compress_opts_ref = compress_options.as_ref();
        let audio_options = input.resolved_audio_options();
        let audio_opts_ref = audio_options.as_ref();
        let bleed = input.resolved_bleed();

        let (image_paths, other_paths): (Vec<_>, Vec<_>) = paths.into_iter().partition(|p| {
            let ext = p.extension().and_then(|e| e.to_str()).unwrap_or("");
            ext.eq_ignore_ascii_case("svg")
                || asset::kind_from_ext(ext)
                    .map(|k| k.is_packable())
                    .unwrap_or(false)
        });

        let asset_type_override =
            resolve_asset_type_override(input.asset_type.as_deref()).map(|s| s.to_string());
        let mut ctx = SyncContext::new(
            input_name,
            &base_path,
            &input.output_path,
            target,
            dry_run,
            &creator,
            &client,
            &studio_sync,
            &debug_sync,
            &mut lockfile,
            &mut studio_expected_files,
            max_concurrent_uploads,
            codegen.clone(),
            asset_type_override,
        );
        ctx.source_exts = source_exts;

        // Every processor appends to one list, so an input that mixes audio,
        // plain images and packed directories still writes a single module.
        let mut codegen_entries = Vec::new();
        seed_web_assets(
            &web,
            &base_path,
            codegen.strip_extension,
            codegen.strip_whitespace,
            &mut codegen_entries,
        );
        // A pack group that can't be loaded keeps the previous module, rather
        // than writing one without its sprites.
        let mut module_complete = true;

        // Non-image assets (audio, models)
        if !other_paths.is_empty() {
            process_raw(
                &mut ctx,
                other_paths,
                compress_opts_ref,
                audio_opts_ref,
                &mut codegen_entries,
            )
            .await;
        }

        let (plain_images, pack_groups) =
            group_packed_images(image_paths, &base_path, input.packable.unwrap_or(false));

        // Individual: SVGs stay on disk and are rasterized lazily inside the
        // processor (alongside the parallel decode/encode pass), so the first
        // asset is written as soon as the first image is ready instead of
        // after every SVG is rasterized.
        if !plain_images.is_empty() {
            let (svg_paths, raster_paths) = split_svg_paths(plain_images);
            process_individual(
                &mut ctx,
                svg_paths,
                raster_paths,
                compress_opts_ref,
                bleed,
                input.svg_scale,
                &mut codegen_entries,
            )
            .await;
        }

        // Packed: every image of a group must be decoded up front for
        // bin-packing and atlas compositing (decode concurrency is
        // chunk-bounded in `pack::load_images`).
        if !pack_groups.is_empty() {
            match resolve_uniform_options(input) {
                Ok(uniform) => {
                    for group in pack_groups {
                        let images = match load_pack_images(
                            group.paths,
                            &base_path,
                            input.svg_scale,
                            input_name,
                        )
                        .await
                        {
                            Ok(images) if images.is_empty() => {
                                log!(
                                    warn,
                                    "No images could be loaded for \"{}\" — skipping",
                                    group.root.display()
                                );
                                module_complete = false;
                                continue;
                            }
                            Ok(images) => images,
                            Err(e) => {
                                log!(
                                    warn,
                                    "Failed to load images for \"{}\": {}",
                                    group.root.display(),
                                    e
                                );
                                ctx.errors += 1;
                                module_complete = false;
                                continue;
                            }
                        };

                        let sheet_meta = load_input_meta(&group.root.to_string_lossy());
                        let sheet_base =
                            sheet_base_name(&group.root, &base_path, input_name, &sheet_meta);
                        process_packed(
                            &mut ctx,
                            &sheet_meta,
                            &sheet_base,
                            images,
                            compress_opts_ref,
                            bleed,
                            uniform.as_ref(),
                            &mut codegen_entries,
                        )
                        .await;
                    }
                }
                Err(e) => {
                    log!(warn, "Invalid cell_fit for \"{}\": {}", input_name, e);
                    ctx.errors += 1;
                    module_complete = false;
                }
            }
        }

        if module_complete {
            write_codegen(&mut ctx, codegen_entries);
        }
        total_errors += ctx.errors;
    }

    if let Err(e) = lockfile.save() {
        log!(warn, "Failed to save lockfile: {}", e);
        total_errors += 1;
    }

    // Cleanup stale files in Studio sync folder (only for Studio target)
    if target == Target::Studio
        && let Some(studio_sync) = &studio_sync
    {
        let expected_files = studio_expected_files.clone();
        let sync_path = studio_sync.sync_path().to_path_buf();

        // Directory walk + stale-file removal off the async runtime (S3).
        tokio::task::spawn_blocking(move || {
            // Safely collect actual files (only files, not directories)
            let actual_files: HashSet<String> = match fs::read_dir(&sync_path) {
                Ok(read_dir) => read_dir
                    .filter_map(|entry| {
                        let entry = match entry {
                            Ok(e) => e,
                            Err(e) => {
                                log!(warn, "Failed to read directory entry: {}", e);
                                return None;
                            }
                        };
                        let path = entry.path();
                        if path.is_file() {
                            path.file_name()
                                .and_then(|n| n.to_str())
                                .map(|s| s.to_string())
                        } else {
                            None
                        }
                    })
                    .collect(),
                Err(e) => {
                    log!(
                        warn,
                        "Failed to read sync directory {}: {}",
                        sync_path.display(),
                        e
                    );
                    HashSet::new()
                }
            };

            // Remove files that are not in our expected set
            for file in actual_files.difference(&expected_files) {
                let file_path = sync_path.join(file);
                if let Err(e) = fs::remove_file(&file_path) {
                    log!(
                        warn,
                        "Failed to remove stale Studio sync file '{}': {}",
                        file,
                        e
                    );
                }
            }
        })
        .await
        .expect("spawn_blocking panicked");
    }

    log!(section, "SUMMARY");
    if total_errors > 0 {
        log!(
            warn,
            "{} error(s) — some assets may not have been processed",
            total_errors
        );
    } else {
        log!(success, "All assets synced");
    }

    Ok(())
}

// Creator helper

pub fn make_creator(config: &Config) -> Result<Creator> {
    match config.creator.creator_type.as_str() {
        "user" => Ok(Creator::User(UserCreator {
            user_id: config.creator.id.to_string(),
        })),
        "group" => Ok(Creator::Group(GroupCreator {
            group_id: config.creator.id.to_string(),
        })),
        other => bail!(
            "Invalid creator type \"{}\"\n  Hint: Must be \"user\" or \"group\"",
            other
        ),
    }
}
