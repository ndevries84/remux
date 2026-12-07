//! Moonfin-only portrait (2:3) generated collection art.
//!
//! Generated collection art is drawn landscape (960x540) like upstream. A
//! Moonfin client, recognised by its app name, is offered a second, portrait
//! (600x900) render of the same art:
//!
//! - its listings advertise `portrait-<tag>` as the Primary image tag, with a
//!   2:3 `PrimaryImageAspectRatio` ([`reshape_listing`]);
//! - `GET .../images/primary?tag=portrait-<tag>` serves that render
//!   ([`serve`]). Image requests carry no reliable auth, so the shape is
//!   chosen by tag, not by client.
//!
//! Every other client, and every request without a `portrait-` tag, is served
//! exactly what upstream serves. Uploaded or provider art is never reshaped,
//! and art that is already portrait (a Duotone cover of a group container's
//! member) is left as upstream drew it.
//!
//! The portrait render is a sibling file, `primary.portrait.generated.jpg`.
//! It has no `media_images` row of its own. Its name carries `.generated`, so
//! the cleanup that removes a collection's generated covers (see
//! `ImageService::remove_generated_covers`) removes it together with the
//! landscape cover it was drawn beside, and it is redrawn on the next request.
//!
//! This is a child of `services::image` so it can use that module's private
//! drawing helpers (`apply_overlay_sync`, `rotate_and_stamp`, the poster
//! queries, ...) without widening any of their visibility.

use std::collections::HashSet;

use super::*;
use crate::api::{BaseItemDto, MediaType};

const PORTRAIT_W: u32 = 600;
const PORTRAIT_H: u32 = 900;

/// The poster field occupies everything above this fraction of the height;
/// the overlay is centred in the band below it.
const BAND_TOP: f32 = 0.62;

/// Configured font sizes are authored against the 960px-wide landscape tile.
const WIDTH_SCALE: f32 = PORTRAIT_W as f32 / OUT_W as f32;

/// Size of a poster stamped by the portrait Row and Scatter layouts.
const ROW_POSTER_W: u32 = 180;
const ROW_POSTER_H: u32 = 270;

/// Most child collections consulted when a parent has to borrow posters.
const CHILD_COLLECTION_LIMIT: u32 = 12;
/// Most posters taken from any single child collection, so one large child
/// cannot crowd the others out of the interleave.
const POSTERS_PER_CHILD: u32 = 6;

/// Prefix that marks a Primary image tag as "serve the portrait render".
const TAG_PREFIX: &str = "portrait-";

/// File stem of the stored portrait render. See the module docs for why it
/// contains `.generated`.
const PORTRAIT_STEM: &str = "primary.portrait.generated";

/// `PrimaryImageAspectRatio` of the portrait render.
pub const ASPECT_RATIO: f32 = PORTRAIT_W as f32 / PORTRAIT_H as f32;

/// Whether the client reporting `app_name` wants portrait collection art:
/// Moonfin's apps report "Moonfin for <platform>", "Moonfin on Github" or a
/// bare "Moonfin". The Moonfin plugin UI inside jellyfin-web reports
/// jellyfin-web's own name and is a stock client.
pub fn prefers_portrait(app_name: &str) -> bool {
    app_name
        .to_ascii_lowercase()
        .starts_with("moonfin")
}

/// The Primary tag advertised to Moonfin for a generated collection whose
/// stock Primary tag is `tag`. It changes whenever `tag` does, so regenerated
/// art busts the client's cache in either shape.
pub fn portrait_tag(tag: &str) -> String {
    format!("{TAG_PREFIX}{tag}")
}

/// Whether an image request's `tag` selects the portrait render.
pub fn is_portrait_tag(tag: &str) -> bool {
    tag.starts_with(TAG_PREFIX)
}

fn is_portrait(image: &db::MediaImage) -> bool {
    matches!((image.width, image.height), (Some(w), Some(h)) if h > w)
}

/// Whether a collection whose stored Primary is `primary` has a portrait
/// variant: its art is generated (or about to be) and is not portrait already.
fn has_portrait_variant(primary: Option<&db::MediaImage>) -> bool {
    primary.is_none_or(|image| is_generated_primary(image) && !is_portrait(image))
}

// ---------------------------------------------------------------------------
// Listings
// ---------------------------------------------------------------------------

/// [`reshape_listing`] for the client reporting `app_name`: the one call each
/// DTO path makes. Any client but Moonfin is left untouched, without a query.
pub async fn reshape_for_client(
    app_name: &str,
    items: &mut [BaseItemDto],
    db: &sqlx::SqlitePool,
) {
    if prefers_portrait(app_name) {
        reshape_listing(items, db).await;
    }
}

/// Offer portrait art for the generated collection art in `items`: its
/// Primary tag becomes the portrait-selecting tag and its aspect ratio 2:3.
/// Anything else (uploaded art, art that is portrait already, a translated
/// cover, items that are not collections) is left as it is. Call only for a
/// client that [`prefers_portrait`]; see [`reshape_for_client`].
async fn reshape_listing(items: &mut [BaseItemDto], db: &sqlx::SqlitePool) {
    let candidates: Vec<Uuid> = items
        .iter()
        .filter(|item| {
            matches!(item.type_, MediaType::BoxSet | MediaType::CollectionFolder)
                && item
                    .image_tags
                    .as_ref()
                    .is_some_and(|tags| {
                        tags.primary
                            .is_some()
                    })
        })
        .map(|item| item.id)
        .collect();
    if candidates.is_empty() {
        return;
    }
    let collections = match collection_ids(db, &candidates).await {
        Ok(ids) => ids,
        Err(e) => {
            tracing::warn!(error = %e, "looking up collections for portrait art failed");
            return;
        }
    };
    let collection_list: Vec<Uuid> = collections
        .iter()
        .copied()
        .collect();
    let images = match db::MediaImage::get_for_media_ids(db, &collection_list).await {
        Ok(images) => images,
        Err(e) => {
            tracing::warn!(error = %e, "loading images for portrait art failed");
            return;
        }
    };
    for item in items {
        if !collections.contains(&item.id) {
            continue;
        }
        let primary = images
            .get(&item.id)
            .and_then(|images| images.get(ImageKind::Primary));
        if !has_portrait_variant(primary) {
            continue;
        }
        let Some(tag) = item
            .image_tags
            .as_mut()
            .and_then(|tags| {
                tags.primary
                    .as_mut()
            })
        else {
            continue;
        };
        // A listing in another language names that language's cover by its
        // own image id: not the cover this variant is drawn from.
        let is_default_cover = match primary {
            Some(image) => {
                *tag == image
                    .id
                    .to_string()
            }
            // No row yet: the tag is the synthetic `<id>-<updated_at>`.
            None => tag.starts_with(
                &item
                    .id
                    .to_string(),
            ),
        };
        if !is_default_cover {
            continue;
        }
        *tag = portrait_tag(tag);
        item.primary_image_aspect_ratio = Some(ASPECT_RATIO);
    }
}

/// The ids among `ids` that are collections.
async fn collection_ids(
    db: &sqlx::SqlitePool,
    ids: &[Uuid],
) -> Result<HashSet<Uuid>, sqlx::Error> {
    let mut found = HashSet::new();
    for chunk in ids.chunks(500) {
        let mut query = sqlx::QueryBuilder::new(
            "SELECT id FROM media WHERE kind = 'collection' AND id IN (",
        );
        let mut separated = query.separated(", ");
        for id in chunk {
            separated.push_bind(id);
        }
        query.push(")");
        found.extend(
            query
                .build_query_scalar::<Uuid>()
                .fetch_all(db)
                .await?,
        );
    }
    Ok(found)
}

// ---------------------------------------------------------------------------
// Serving
// ---------------------------------------------------------------------------

/// A served image: bytes, content type, cache key for processed variants and
/// whether it came from a remote URL (never, here).
pub type Served = (Vec<u8>, String, String, bool);

/// The portrait render a request for `kind` with `tag` asks for, or `None`
/// when the request is not for one and is served as upstream does: not a
/// `portrait-` tag, not a collection's Primary, art that is not generated or
/// is portrait already.
pub async fn serve(
    data_dir: &std::path::Path,
    media: &db::Media,
    kind: ImageKind,
    tag: Option<&str>,
    db: &sqlx::SqlitePool,
) -> anyhow::Result<Option<Served>> {
    if media.kind != db::MediaKind::Collection
        || kind != ImageKind::Primary
        || !tag.is_some_and(is_portrait_tag)
        || !has_portrait_variant(
            media
                .images
                .get(ImageKind::Primary),
        )
    {
        return Ok(None);
    }
    // Make sure the landscape cover, and so its row, exists: it is what the
    // portrait render is stored and keyed beside.
    let landscape =
        ImageService::library_image(data_dir, media.id, &media.title, db).await?;
    let (width, height) = image_dimensions(&landscape)?;
    if height > width {
        // Drawn portrait by upstream already (a Duotone group member).
        return Ok(None);
    }
    let path = ImageService::image_path(data_dir, media.id, PORTRAIT_STEM, "jpg");
    let bytes = match tokio::fs::read(&path).await {
        Ok(bytes) => bytes,
        Err(_) => {
            let bytes = render(media, &media.title, db).await?;
            ImageService::write_image_to_disk(&path, &bytes).await?;
            bytes
        }
    };
    let row_id = db::MediaImage::get_for_media(db, &media.id)
        .await
        .ok()
        .and_then(|images| {
            images
                .get(ImageKind::Primary)
                .map(|image| {
                    image
                        .id
                        .to_string()
                })
        })
        .unwrap_or_else(|| format!("placeholder:{}", media.id));
    Ok(Some((
        bytes,
        "image/jpeg".to_string(),
        format!("{row_id}:portrait"),
        false,
    )))
}

// ---------------------------------------------------------------------------
// Rendering
// ---------------------------------------------------------------------------

/// Draw `collection`'s portrait art: the same inputs as the landscape art
/// (`ImageService::generate_localized`), laid out for 600x900.
async fn render(
    collection: &db::Media,
    name: &str,
    db: &sqlx::SqlitePool,
) -> anyhow::Result<Vec<u8>> {
    let config = collection
        .collection_image_config
        .clone();
    let layout = config
        .as_ref()
        .map(|c| c.layout)
        .unwrap_or_default();
    let brand_color = config
        .as_ref()
        .and_then(|config| match &config.overlay {
            CollectionOverlay::StreamingLogo { provider_name, .. } => provider_name
                .as_deref()
                .and_then(crate::services::stream_provider::StreamProvider::brand_color)
                .and_then(parse_hex_color),
            _ => None,
        });
    let configured_color = config
        .as_ref()
        .and_then(|config| {
            config
                .background_color
                .as_ref()
                .and_then(|color| parse_hex_color(color.as_ref()))
        })
        .or(brand_color);
    let duotone = layout == CollectionPosterLayout::Duotone;

    // A custom background is the whole composition, so no posters are fetched
    // for it.
    let custom_background_path = config
        .as_ref()
        .and_then(|_| {
            collection
                .images
                .get(ImageKind::Backdrop)
                .or_else(|| match existing_cover(collection) {
                    Some(ExistingCover::Source(primary)) => Some(primary),
                    _ => None,
                })
                .map(|image| {
                    image
                        .path
                        .clone()
                })
        });
    let custom_background = match custom_background_path {
        Some(path) => {
            let loaded = if path.contains("://") {
                ImageService::fetch_rgba(&path).await
            } else {
                ImageService::read_rgba(&path).await
            };
            loaded.ok()
        }
        None => None,
    };

    let poster_limit = match layout {
        CollectionPosterLayout::Grid => GRID_SOURCE_POSTER_LIMIT as u32,
        CollectionPosterLayout::Duotone => {
            duotone_cover::Aspect::Portrait.slices() as u32
        }
        _ => 4,
    };
    let poster_urls = if custom_background.is_some()
        || layout == CollectionPosterLayout::None
    {
        Vec::new()
    } else if duotone
        && collection.collection_media_kind == Some(db::CollectionMediaKind::Collection)
    {
        container_poster_urls(collection, db, poster_limit).await
    } else {
        collect_poster_urls(collection.id, collection, db, poster_limit, None).await
    };
    let poster_urls =
        with_borrowed_posters(poster_urls, collection, db, poster_limit).await;

    if poster_urls.is_empty() && config.is_none() {
        return render_label_fallback(collection, name, db).await;
    }

    let posters =
        ImageService::load_poster_images(&poster_urls, poster_limit as usize).await;
    let logo = match config
        .as_ref()
        .map(|c| &c.overlay)
    {
        Some(CollectionOverlay::StreamingLogo { provider_name, .. }) => {
            provider_wordmark(provider_name.as_deref())
        }
        _ => None,
    };
    let overlay = config
        .as_ref()
        .map(|c| {
            c.overlay
                .clone()
        })
        .unwrap_or(CollectionOverlay::None);
    let name = name.to_string();
    let bytes = tokio::task::spawn_blocking(move || -> anyhow::Result<Vec<u8>> {
        let art = compose(Composition {
            layout,
            background_color: configured_color.unwrap_or([0, 0, 0]),
            seed: configured_color,
            glow: brand_color,
            custom_background: custom_background.as_ref(),
            posters: &posters,
            overlay: &overlay,
            name: &name,
            logo: logo.as_ref(),
        })?;
        encode_jpeg_rgba(art)
    })
    .await??;
    Ok(bytes)
}

/// The no-config fallback, as upstream draws it: a dimmed backdrop of a member
/// with the name on it, here cropped to fill the portrait shape.
async fn render_label_fallback(
    collection: &db::Media,
    name: &str,
    db: &sqlx::SqlitePool,
) -> anyhow::Result<Vec<u8>> {
    // `generate_localized` has no poster to show either, so it looks for a
    // backdrop; this mirrors that lookup.
    let background = match find_backdrop_url_from_collection(collection, db).await {
        Ok(src) => {
            let loaded = if src.contains("://") {
                ImageService::fetch_rgb(&src).await
            } else {
                ImageService::read_rgb(&src).await
            };
            match loaded {
                Ok(img) => apply_dark_overlay(
                    DynamicImage::ImageRgb8(img)
                        .resize_to_fill(
                            PORTRAIT_W,
                            PORTRAIT_H,
                            image::imageops::FilterType::Lanczos3,
                        )
                        .into_rgb8(),
                ),
                Err(_) => RgbImage::from_pixel(PORTRAIT_W, PORTRAIT_H, Rgb([0, 0, 0])),
            }
        }
        Err(_) => RgbImage::from_pixel(PORTRAIT_W, PORTRAIT_H, Rgb([0, 0, 0])),
    };
    encode_jpeg(draw_portrait_label(background, name)?)
}

/// Everything [`compose`] draws a portrait cover from.
struct Composition<'a> {
    layout: CollectionPosterLayout,
    /// Colour of the plain background, when no custom one is set.
    background_color: [u8; 3],
    /// The configured colour; Duotone derives one from the posters without it.
    seed: Option<[u8; 3]>,
    /// Brand colour bloomed behind a Duotone streaming logo.
    glow: Option<[u8; 3]>,
    custom_background: Option<&'a RgbaImage>,
    posters: &'a [RgbaImage],
    overlay: &'a CollectionOverlay,
    name: &'a str,
    logo: Option<&'a RgbaImage>,
}

/// Where the overlay sits on a portrait cover.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Placement {
    /// Centred on the whole canvas (no posters).
    Centre,
    /// Centred in the lower band under the poster field.
    LowerBand,
}

/// Pure CPU composition of one portrait cover: background (custom, Duotone
/// or brand gradient), poster field, then the overlay with a scrim under the
/// lower band so text stays legible.
fn compose(c: Composition<'_>) -> anyhow::Result<RgbaImage> {
    let has_custom_background = c
        .custom_background
        .is_some();

    if c.layout == CollectionPosterLayout::Duotone {
        let aspect = duotone_cover::Aspect::Portrait;
        let seed = c
            .seed
            .unwrap_or_else(|| duotone_cover::seed_color(c.posters, c.name));
        let mut canvas = match c.custom_background {
            Some(image) => fit_background(image),
            None => duotone_cover::render(c.posters, seed, c.name, aspect),
        };
        apply_overlay_sync(
            &mut canvas,
            c.overlay,
            c.name,
            c.logo
                .cloned(),
            OverlayArea::duotone(
                aspect,
                Some(
                    c.glow
                        .unwrap_or(seed),
                ),
            ),
        )?;
        return Ok(canvas);
    }

    let mut canvas = match c.custom_background {
        Some(image) => fit_background(image),
        None => portrait_gradient(c.background_color),
    };

    // Posters-only art has no text band to reserve, so the poster sheet
    // covers the whole canvas instead of the upper field.
    if matches!(c.overlay, CollectionOverlay::None)
        && c.layout != CollectionPosterLayout::None
        && !has_custom_background
        && !c
            .posters
            .is_empty()
    {
        let count = c
            .posters
            .len()
            .min(GRID_POSTER_LIMIT);
        stamp_cover_sheet(&mut canvas, &c.posters[..count]);
        apply_bottom_scrim(&mut canvas, 0.68, 0.55);
        return Ok(canvas);
    }
    if c.posters
        .is_empty()
        && !has_custom_background
    {
        canvas = fallback_gradient(c.background_color);
        if matches!(c.overlay, CollectionOverlay::None) {
            // Nothing else identifies the tile, so print the name on it.
            let name_overlay = CollectionOverlay::Text {
                text: None,
                font_size: Some(80),
                font_family: None,
                font_weight: Some(CollectionFontWeight::Bold),
            };
            draw_overlay(&mut canvas, &name_overlay, c.name, None, Placement::Centre)?;
            return Ok(canvas);
        }
    }

    let max_n = if c.layout == CollectionPosterLayout::Grid {
        GRID_ROWS * GRID_COLS
    } else {
        4
    };
    let n = c
        .posters
        .len()
        .min(max_n);
    if c.layout != CollectionPosterLayout::None && n > 0 && !has_custom_background {
        if c.layout == CollectionPosterLayout::Grid {
            stamp_grid_plane(&mut canvas, &c.posters[..n]);
        } else {
            let positions = row_positions(c.layout, n);
            for idx in (0..n).rev() {
                let (cx, cy, angle_deg) = positions[idx];
                let resized = image::imageops::resize(
                    &c.posters[idx],
                    ROW_POSTER_W,
                    ROW_POSTER_H,
                    image::imageops::FilterType::Lanczos3,
                );
                rotate_and_stamp(&mut canvas, resized, cx, cy, angle_deg);
            }
        }
    }

    let placement = if c.layout == CollectionPosterLayout::None {
        Placement::Centre
    } else {
        Placement::LowerBand
    };
    if placement == Placement::LowerBand {
        apply_bottom_scrim(&mut canvas, BAND_TOP - 0.1, 0.75);
    }
    draw_overlay(&mut canvas, c.overlay, c.name, c.logo, placement)?;
    Ok(canvas)
}

/// Draw the overlay centred on the canvas or in its lower band. A band is
/// drawn on a copy of it and put back, since the shared overlay renderer
/// centres vertically on the canvas it is given.
fn draw_overlay(
    canvas: &mut RgbaImage,
    overlay: &CollectionOverlay,
    name: &str,
    logo: Option<&RgbaImage>,
    placement: Placement,
) -> anyhow::Result<()> {
    let overlay = scaled_to_portrait(overlay);
    let logo = logo.cloned();
    let (width, height) = canvas.dimensions();
    match placement {
        Placement::Centre => apply_overlay_sync(
            canvas,
            &overlay,
            name,
            logo,
            centred_area(width, height * 9 / 25),
        ),
        Placement::LowerBand => {
            let top = (height as f32 * BAND_TOP) as u32;
            let mut band =
                image::imageops::crop_imm(canvas, 0, top, width, height - top)
                    .to_image();
            apply_overlay_sync(
                &mut band,
                &overlay,
                name,
                logo,
                centred_area(width, (height as f32 * 0.14) as u32),
            )?;
            image::imageops::replace(canvas, &band, 0, top.into());
            Ok(())
        }
    }
}

/// Overlay area centred horizontally on a canvas `width` wide.
fn centred_area(width: u32, logo_max_h: u32) -> OverlayArea {
    OverlayArea {
        centered: true,
        left: 0,
        text_max_w: width as f32 * 0.85,
        text_top: None,
        logo_max_w: (width as f32 * 0.7) as u32,
        logo_max_h,
        logo_center_y: None,
        glow: None,
    }
}

/// `overlay` with its font size scaled from the 960px-wide landscape tile it
/// is authored against to the portrait one.
fn scaled_to_portrait(overlay: &CollectionOverlay) -> CollectionOverlay {
    match overlay {
        CollectionOverlay::Text {
            text,
            font_size,
            font_family,
            font_weight,
        } => CollectionOverlay::Text {
            text: text.clone(),
            font_size: Some(((*font_size).unwrap_or(90) as f32 * WIDTH_SCALE) as u32),
            font_family: *font_family,
            font_weight: *font_weight,
        },
        other => other.clone(),
    }
}

/// [`draw_label`] for a portrait canvas, which sizes and centres by the
/// image's own dimensions rather than the landscape constants.
fn draw_portrait_label(mut img: RgbImage, name: &str) -> anyhow::Result<RgbImage> {
    let font = FontRef::try_from_slice(FONT_BOLD)
        .map_err(|e| anyhow::anyhow!("font load failed: {e:?}"))?;
    let (width, height) = img.dimensions();
    // Sized from the shorter side, shrunk until it fits within 90% of the width.
    let mut scale = PxScale::from(width.min(height) as f32 * 0.20);
    let max_width = width as f32 * MAX_TEXT_FRACTION;
    let mut text_width = measure_text_width(&font, scale, name);
    if text_width > max_width {
        scale = PxScale::from(scale.x * max_width / text_width);
        text_width = measure_text_width(&font, scale, name);
    }
    let text_height = {
        let scaled = font.as_scaled(scale);
        scaled.ascent() - scaled.descent()
    };
    let x = ((width as f32 - text_width) / 2.0) as i32;
    let y = ((height as f32 - text_height) / 2.0) as i32;
    draw_text_mut(&mut img, Rgb([255, 255, 255]), x, y, scale, &font, name);
    Ok(img)
}

// --- Poster field -----------------------------------------------------------

/// Rows and columns of the Grid layout's projected sheet.
const GRID_COLS: usize = 2;
const GRID_ROWS: usize = 3;
const GRID_CELL_W: u32 = 200;
const GRID_CELL_H: u32 = 300;

/// Poster positions (canvas centre x, centre y, clockwise angle in degrees)
/// for the Row and Scatter layouts: 2:3 posters stacked in the field above
/// the lower band.
fn row_positions(layout: CollectionPosterLayout, n: usize) -> Vec<(i64, i64, f32)> {
    match layout {
        // A tidy, barely overlapping 2x2 stagger.
        CollectionPosterLayout::Row => match n {
            1 => vec![(300, 260, 0.0)],
            2 => vec![(190, 235, 0.0), (410, 315, 0.0)],
            3 => vec![(185, 170, 0.0), (415, 235, 0.0), (300, 420, 0.0)],
            _ => vec![
                (185, 140, 0.0),
                (415, 205, 0.0),
                (185, 410, 0.0),
                (415, 475, 0.0),
            ],
        },
        CollectionPosterLayout::Scatter => match n {
            1 => vec![(300, 260, 0.0)],
            2 => vec![(185, 230, -12.0), (415, 310, 13.0)],
            3 => vec![(175, 160, -15.0), (425, 225, 11.0), (290, 425, -9.0)],
            _ => vec![
                (175, 150, -15.0),
                (425, 205, 12.0),
                (175, 405, 9.0),
                (425, 465, -13.0),
            ],
        },
        _ => Vec::new(),
    }
}

/// Build a 2x3 poster sheet, then project it as a single skewed plane that
/// bleeds off the top and sides of the poster field above the overlay band.
fn stamp_grid_plane(canvas: &mut RgbaImage, posters: &[RgbaImage]) {
    let columns = GRID_COLS as u32;
    let rows = GRID_ROWS as u32;
    let grid_w = columns * GRID_CELL_W + (columns - 1) * GRID_GUTTER;
    let grid_h = rows * GRID_CELL_H + (rows - 1) * GRID_GUTTER;
    let mut grid = RgbaImage::new(grid_w, grid_h);

    let prepared: Vec<RgbaImage> = posters
        .iter()
        .map(|poster| {
            let mut resized = image::imageops::resize(
                poster,
                GRID_CELL_W,
                GRID_CELL_H,
                image::imageops::FilterType::Lanczos3,
            );
            apply_rounded_corners(&mut resized);
            resized
        })
        .collect();
    // Fewer posters than cells reuse the prepared ones cyclically.
    for idx in 0..GRID_COLS * GRID_ROWS {
        let poster = &prepared[idx % prepared.len()];
        let x = (idx % GRID_COLS) as u32 * (GRID_CELL_W + GRID_GUTTER);
        let y = (idx / GRID_COLS) as u32 * (GRID_CELL_H + GRID_GUTTER);
        image::imageops::overlay(&mut grid, poster, x.into(), y.into());
    }

    // The landscape grid's affine projection (a subtle clockwise rotation and
    // horizontal shear), scaled up so the plane fills the poster field.
    let k = 1.5f32;
    let (a, b, c, d) = (0.74f32 * k, -0.23f32 * k, 0.23f32 * k, 0.71f32 * k);
    let determinant = a * d - b * c;
    let (centre_x, centre_y) = (290.0f32, 215.0f32);
    let half_w = grid_w as f32 / 2.0;
    let half_h = grid_h as f32 / 2.0;
    let (out_w, out_h) = canvas.dimensions();
    let mut projected = RgbaImage::new(out_w, out_h);
    for y in 0..out_h {
        for x in 0..out_w {
            let dx = x as f32 - centre_x;
            let dy = y as f32 - centre_y;
            let src_x = (d * dx - b * dy) / determinant + half_w;
            let src_y = (-c * dx + a * dy) / determinant + half_h;
            if let Some(pixel) = sample_bilinear(&grid, src_x, src_y) {
                projected.put_pixel(x, y, pixel);
            }
        }
    }
    image::imageops::overlay(canvas, &projected, 0, 0);
}

/// Poster sheet used by posters-only art: a 3x3 grid of 2:3 posters with thin
/// gutters, rotated slightly about the canvas centre. The sheet is larger than
/// the rotated canvas, so the whole image is covered and posters bleed off
/// every edge evenly. A single poster simply fills the canvas.
fn stamp_cover_sheet(canvas: &mut RgbaImage, posters: &[RgbaImage]) {
    const COLS: u32 = 3;
    const ROWS: u32 = 3;
    const CELL_W: u32 = 250;
    const CELL_H: u32 = 375;
    const GUTTER: u32 = 8;
    const TILT_DEG: f32 = -7.0;

    let (out_w, out_h) = canvas.dimensions();
    if posters.len() == 1 {
        let filled = DynamicImage::ImageRgba8(posters[0].clone())
            .resize_to_fill(out_w, out_h, image::imageops::FilterType::Lanczos3)
            .into_rgba8();
        image::imageops::overlay(canvas, &filled, 0, 0);
        return;
    }

    let sheet_w = COLS * CELL_W + (COLS - 1) * GUTTER;
    let sheet_h = ROWS * CELL_H + (ROWS - 1) * GUTTER;
    let mut sheet = RgbaImage::new(sheet_w, sheet_h);
    let prepared: Vec<RgbaImage> = posters
        .iter()
        .map(|poster| {
            let mut resized = image::imageops::resize(
                poster,
                CELL_W,
                CELL_H,
                image::imageops::FilterType::Lanczos3,
            );
            apply_rounded_corners(&mut resized);
            resized
        })
        .collect();
    // Shift each row by one so a short poster list never repeats down a column.
    for row in 0..ROWS {
        for col in 0..COLS {
            let idx = (row * COLS + col + row) as usize % prepared.len();
            let x = col * (CELL_W + GUTTER);
            let y = row * (CELL_H + GUTTER);
            image::imageops::overlay(&mut sheet, &prepared[idx], x.into(), y.into());
        }
    }

    let (sin_t, cos_t) = (TILT_DEG * std::f32::consts::PI / 180.0).sin_cos();
    let (half_sw, half_sh) = (sheet_w as f32 / 2.0, sheet_h as f32 / 2.0);
    let (cx, cy) = (out_w as f32 / 2.0, out_h as f32 / 2.0);
    let mut projected = RgbaImage::new(out_w, out_h);
    for y in 0..out_h {
        for x in 0..out_w {
            let dx = x as f32 - cx;
            let dy = y as f32 - cy;
            // Inverse rotation back into sheet space.
            let src_x = dx * cos_t + dy * sin_t + half_sw;
            let src_y = -dx * sin_t + dy * cos_t + half_sh;
            if let Some(pixel) = sample_bilinear(&sheet, src_x, src_y) {
                projected.put_pixel(x, y, pixel);
            }
        }
    }
    image::imageops::overlay(canvas, &projected, 0, 0);
}

/// Bilinear sample of `img` at (`x`, `y`); `None` outside it.
fn sample_bilinear(img: &RgbaImage, x: f32, y: f32) -> Option<Rgba<u8>> {
    if x < 0.0
        || y < 0.0
        || x >= (img.width() - 1) as f32
        || y >= (img.height() - 1) as f32
    {
        return None;
    }
    let (x0, y0) = (x as u32, y as u32);
    let (tx, ty) = (x.fract(), y.fract());
    let p00 = img
        .get_pixel(x0, y0)
        .0;
    let p10 = img
        .get_pixel(x0 + 1, y0)
        .0;
    let p01 = img
        .get_pixel(x0, y0 + 1)
        .0;
    let p11 = img
        .get_pixel(x0 + 1, y0 + 1)
        .0;
    let mut out = [0u8; 4];
    for channel in 0..4 {
        let top =
            p00[channel] as f32 + (p10[channel] as f32 - p00[channel] as f32) * tx;
        let bottom =
            p01[channel] as f32 + (p11[channel] as f32 - p01[channel] as f32) * tx;
        out[channel] = (top + (bottom - top) * ty) as u8;
    }
    Some(Rgba(out))
}

// --- Backgrounds ------------------------------------------------------------

/// The brand gradient, as upstream's `gradient_background` at portrait size.
fn portrait_gradient(color: [u8; 3]) -> RgbaImage {
    RgbaImage::from_fn(PORTRAIT_W, PORTRAIT_H, |_, y| {
        let t = y as f32 / (PORTRAIT_H - 1) as f32;
        let factor = 0.7 + t * 0.3;
        Rgba([
            (color[0] as f32 * factor) as u8,
            (color[1] as f32 * factor) as u8,
            (color[2] as f32 * factor) as u8,
            255,
        ])
    })
}

/// Portrait background for art with no posters: the brand gradient, or a soft
/// slate gradient when the configured colour is (near) black, so the tile is
/// never a flat black rectangle.
fn fallback_gradient(color: [u8; 3]) -> RgbaImage {
    if !color
        .iter()
        .all(|c| *c < 48)
    {
        return portrait_gradient(color);
    }
    let top = [58.0f32, 70.0, 104.0];
    let bottom = [22.0f32, 26.0, 42.0];
    RgbaImage::from_fn(PORTRAIT_W, PORTRAIT_H, |_, y| {
        let t = y as f32 / (PORTRAIT_H - 1) as f32;
        Rgba([
            (top[0] + (bottom[0] - top[0]) * t) as u8,
            (top[1] + (bottom[1] - top[1]) * t) as u8,
            (top[2] + (bottom[2] - top[2]) * t) as u8,
            255,
        ])
    })
}

/// A custom background as the portrait canvas: a portrait image covers it,
/// but a wide card (a logo on black, say) must stay whole, not be cropped.
fn fit_background(image: &RgbaImage) -> RgbaImage {
    if image.width() >= image.height() {
        return fit_background_contained(image);
    }
    DynamicImage::ImageRgba8(image.clone())
        .resize_to_fill(
            PORTRAIT_W,
            PORTRAIT_H,
            image::imageops::FilterType::Lanczos3,
        )
        .into_rgba8()
}

/// Mean colour of the outermost 3px ring of `img` and whether that ring is
/// uniform (mean absolute deviation per channel under 10).
fn edge_ring_colour(img: &RgbaImage) -> ([u8; 3], bool) {
    const RING: u32 = 3;
    let (w, h) = img.dimensions();
    let ring = RING
        .min(w / 2)
        .min(h / 2)
        .max(1);
    let mut pixels: Vec<[u8; 3]> = Vec::new();
    for y in 0..h {
        for x in 0..w {
            if x < ring || y < ring || x >= w - ring || y >= h - ring {
                let p = img.get_pixel(x, y);
                // Transparent pixels read as black, matching how they composite.
                let a = p[3] as u32;
                pixels.push([
                    (p[0] as u32 * a / 255) as u8,
                    (p[1] as u32 * a / 255) as u8,
                    (p[2] as u32 * a / 255) as u8,
                ]);
            }
        }
    }
    let n = pixels
        .len()
        .max(1) as f32;
    let mut mean = [0f32; 3];
    for p in &pixels {
        for c in 0..3 {
            mean[c] += p[c] as f32;
        }
    }
    for m in &mut mean {
        *m /= n;
    }
    let mut dev = 0f32;
    for p in &pixels {
        for c in 0..3 {
            dev += (p[c] as f32 - mean[c]).abs();
        }
    }
    let uniform = dev / (n * 3.0) < 10.0;
    ([mean[0] as u8, mean[1] as u8, mean[2] as u8], uniform)
}

/// Portrait canvas for a background that is not portrait-shaped: the whole
/// image is scaled to the canvas width and centred vertically. The leftover
/// bands are a solid fill when the image border is uniform, otherwise a
/// blurred, darkened, cover-scaled copy of the image itself.
fn fit_background_contained(image: &RgbaImage) -> RgbaImage {
    let (out_w, out_h) = (PORTRAIT_W, PORTRAIT_H);
    let (edge, uniform) = edge_ring_colour(image);
    let mut canvas = if uniform {
        RgbaImage::from_pixel(out_w, out_h, Rgba([edge[0], edge[1], edge[2], 255]))
    } else {
        let cover = DynamicImage::ImageRgba8(image.clone())
            .resize_to_fill(out_w / 4, out_h / 4, image::imageops::FilterType::Triangle)
            .into_rgba8();
        let mut blurred = image::imageops::blur(&cover, 8.0);
        for p in blurred.pixels_mut() {
            for c in 0..3 {
                p[c] = (p[c] as f32 * 0.45) as u8;
            }
            p[3] = 255;
        }
        image::imageops::resize(
            &blurred,
            out_w,
            out_h,
            image::imageops::FilterType::Triangle,
        )
    };
    let fit_h = ((image.height() as f64 * out_w as f64 / image.width() as f64).round()
        as u32)
        .clamp(1, out_h);
    let fitted = image::imageops::resize(
        image,
        out_w,
        fit_h,
        image::imageops::FilterType::Lanczos3,
    );
    let top = ((out_h - fit_h) / 2) as i64;
    image::imageops::overlay(&mut canvas, &fitted, 0, top);
    canvas
}

/// Darken the bottom of the canvas with a vertical black gradient (alpha 0 at
/// `start_frac` of the height rising to `max_alpha` at the bottom edge), so the
/// overlay stays legible over the poster field.
fn apply_bottom_scrim(canvas: &mut RgbaImage, start_frac: f32, max_alpha: f32) {
    let (w, h) = canvas.dimensions();
    let start = (h as f32 * start_frac) as u32;
    let span = h
        .saturating_sub(start)
        .max(1) as f32;
    for y in start..h {
        let t = (y - start) as f32 / span;
        let keep = 1.0 - max_alpha * t;
        for x in 0..w {
            let pixel = canvas.get_pixel_mut(x, y);
            pixel[0] = (pixel[0] as f32 * keep) as u8;
            pixel[1] = (pixel[1] as f32 * keep) as u8;
            pixel[2] = (pixel[2] as f32 * keep) as u8;
        }
    }
}

// --- Posters borrowed from child collections --------------------------------

/// Primary (else backdrop) image path of a content item.
fn poster_path(media: &db::Media) -> Option<String> {
    media
        .images
        .get(ImageKind::Primary)
        .or_else(|| {
            media
                .images
                .get(ImageKind::Backdrop)
        })
        .map(|image| {
            image
                .path
                .clone()
        })
}

/// Query for the child collections of a "collection of collections". A smart
/// parent (e.g. `collection_id in [...]`) selects them by filter; a manual
/// group container holds them via `parent_id`. `None` for collections that are
/// not collections of collections.
fn child_collections_filter(collection: &db::Media) -> Option<db::MediaFilter> {
    if collection.kind != db::MediaKind::Collection
        || collection.collection_media_kind != Some(db::CollectionMediaKind::Collection)
    {
        return None;
    }
    let mut filter = db::MediaFilter {
        kind: Some(vec![db::MediaKind::Collection]),
        limit: Some(CHILD_COLLECTION_LIMIT),
        ..Default::default()
    };
    if collection.collection_kind == Some(db::CollectionKind::Smart) {
        filter.filter_rules = Some(
            collection
                .parse_smart_filter()
                .cloned()?,
        );
    } else {
        filter.parent_id = Some(collection.id);
    }
    Some(filter)
}

/// Round-robin merge of per-source path lists, de-duplicated, up to `limit`.
fn interleave_paths(sources: Vec<Vec<String>>, limit: usize) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let longest = sources
        .iter()
        .map(Vec::len)
        .max()
        .unwrap_or(0);
    for i in 0..longest {
        for source in &sources {
            if let Some(path) = source.get(i)
                && out.len() < limit
                && seen.insert(path.clone())
            {
                out.push(path.clone());
            }
        }
    }
    out
}

/// Posters borrowed from a parent's child collections. Each child is resolved
/// as the generator resolves a normal collection (a smart child by evaluating
/// its own filter), because a smart child has no stored membership to read.
/// Server-side art, so no user policy is applied.
async fn borrow_child_posters(
    collection: &db::Media,
    db: &sqlx::SqlitePool,
    limit: u32,
) -> Vec<String> {
    let Some(filter) = child_collections_filter(collection) else {
        return Vec::new();
    };
    let Ok(children) = db::Media::get_by_filter(db, &filter).await else {
        return Vec::new();
    };
    let mut per_child = Vec::new();
    for child in children
        .records
        .iter()
        .filter(|c| c.id != collection.id)
    {
        let child_filter = db::MediaFilter {
            limit: Some(POSTERS_PER_CHILD.saturating_mul(2)),
            ..collection_item_filter(child, None)
        };
        let Ok(items) = db::Media::get_by_filter(db, &child_filter).await else {
            continue;
        };
        let paths: Vec<String> = items
            .records
            .iter()
            // Never reuse a nested collection's own generated art as a poster.
            .filter(|m| m.kind != db::MediaKind::Collection)
            .filter_map(poster_path)
            .take(POSTERS_PER_CHILD as usize)
            .collect();
        if !paths.is_empty() {
            per_child.push(paths);
        }
    }
    interleave_paths(per_child, limit as usize)
}

/// `own`, topped up from the child collections when a parent found too few
/// posters of its own (a smart collection of collections finds none: it has no
/// stored members). Posters it already found stay first.
async fn with_borrowed_posters(
    own: Vec<String>,
    collection: &db::Media,
    db: &sqlx::SqlitePool,
    limit: u32,
) -> Vec<String> {
    if own.len() >= limit as usize {
        return own;
    }
    let borrowed = borrow_child_posters(collection, db, limit).await;
    let mut seen: HashSet<String> = own
        .iter()
        .cloned()
        .collect();
    let mut out = own;
    for path in borrowed {
        if out.len() >= limit as usize {
            break;
        }
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use axum_test::TestServer;
    use http::header::{AUTHORIZATION, HeaderValue};
    use serde_json::{Value, json};

    use super::*;
    use crate::integration_test::TestGuard;

    // --- Client and tag recognition ---------------------------------------

    #[test]
    fn only_moonfin_clients_prefer_portrait_collection_art() {
        // Names Moonfin sends (moonfin-core lib/di/injection.dart `_clientName`).
        for moonfin in [
            "Moonfin for tvOS",
            "Moonfin for Android TV",
            "Moonfin for Android",
            "Moonfin for iOS",
            "Moonfin for macOS",
            "Moonfin for Windows",
            "Moonfin for Linux",
            "Moonfin for Web",
            "Moonfin on Github",
            "Moonfin",
            "moonfin",
        ] {
            assert!(
                prefers_portrait(moonfin),
                "{moonfin} should prefer portrait"
            );
        }
        for other in [
            "Jellyfin Web",
            "Jellyfin Android",
            "Swiftfin",
            "Swiftfin iOS",
            "Infuse-Direct",
            "SenPlayer",
            "Plezy",
            "Generic",
            "Unknown",
            "",
        ] {
            assert!(!prefers_portrait(other), "{other:?} must keep wide art");
        }
    }

    #[test]
    fn the_portrait_tag_round_trips_and_stock_tags_are_not_portrait() {
        let tag = "5b9c1c6e-0f3b-4a5f-9c52-2f2f6c9f2a11";
        assert!(is_portrait_tag(&portrait_tag(tag)));
        assert!(!is_portrait_tag(tag));
        assert!(!is_portrait_tag(&format!("{tag}-portrait")));
        assert!(!is_portrait_tag(""));
        assert!((ASPECT_RATIO - 2.0 / 3.0).abs() < 1e-6);
    }

    fn row(path: &str, width: i64, height: i64) -> db::MediaImage {
        db::MediaImage {
            id: Uuid::new_v4(),
            media_id: Uuid::new_v4(),
            image_type: "primary".into(),
            image_index: 0,
            path: path.into(),
            width: Some(width),
            height: Some(height),
        }
    }

    #[test]
    fn only_wide_generated_art_has_a_portrait_variant() {
        // About to be generated.
        assert!(has_portrait_variant(None));
        // Generated: by name, and an older unmarked cover by its size.
        assert!(has_portrait_variant(Some(&row(
            "/d/primary.generated.jpg",
            960,
            540
        ))));
        assert!(has_portrait_variant(Some(&row("/d/primary.jpg", 960, 540))));
        // Uploaded or provider art is never reshaped.
        assert!(!has_portrait_variant(Some(&row(
            "/d/primary.jpg",
            300,
            450
        ))));
        assert!(
            !has_portrait_variant(Some(&row("https://image/p.jpg", 960, 540)))
                || is_generated_primary(&row("https://image/p.jpg", 960, 540))
        );
        // Generated but portrait already (a Duotone group member).
        assert!(!has_portrait_variant(Some(&row(
            "/d/primary.generated.jpg",
            600,
            900
        ))));
    }

    // --- Composition --------------------------------------------------------

    fn test_posters() -> Vec<RgbaImage> {
        (0..9u32)
            .map(|i| {
                RgbaImage::from_fn(200, 300, |x, y| {
                    Rgba([
                        (i * 28 + x / 2) as u8,
                        (255 - ((i * 20 + y / 3) % 255)) as u8,
                        ((x + y + i * 40) % 256) as u8,
                        255,
                    ])
                })
            })
            .collect()
    }

    fn text_overlay(text: &str) -> CollectionOverlay {
        CollectionOverlay::Text {
            text: Some(text.into()),
            font_size: Some(90),
            font_family: None,
            font_weight: None,
        }
    }

    fn compose_with(
        layout: CollectionPosterLayout,
        n: usize,
        overlay: &CollectionOverlay,
    ) -> RgbaImage {
        let posters = test_posters();
        compose(Composition {
            layout,
            background_color: [120, 30, 60],
            seed: None,
            glow: None,
            custom_background: None,
            posters: &posters[..n],
            overlay,
            name: "Fallback",
            logo: None,
        })
        .unwrap()
    }

    #[test]
    fn composition_is_600_by_900_for_every_layout_and_overlay() {
        for layout in [
            CollectionPosterLayout::Grid,
            CollectionPosterLayout::Row,
            CollectionPosterLayout::Scatter,
            CollectionPosterLayout::None,
            CollectionPosterLayout::Duotone,
        ] {
            for overlay in [CollectionOverlay::None, text_overlay("Marvel Universe")] {
                for n in [0usize, 3] {
                    let canvas = compose_with(layout, n, &overlay);
                    assert_eq!(
                        (canvas.width(), canvas.height()),
                        (PORTRAIT_W, PORTRAIT_H),
                        "{layout:?} n={n}"
                    );
                }
            }
        }
    }

    /// Fraction of a coarse pixel grid whose colour is not (near) black.
    fn lit_fraction(img: &RgbaImage) -> f32 {
        let (mut lit, mut total) = (0u32, 0u32);
        for gy in 0..30u32 {
            for gx in 0..20u32 {
                let p = img.get_pixel(gx * 30 + 15, gy * 30 + 15);
                total += 1;
                if p[0]
                    .max(p[1])
                    .max(p[2])
                    > 24
                {
                    lit += 1;
                }
            }
        }
        lit as f32 / total as f32
    }

    #[test]
    fn posters_only_art_covers_the_whole_canvas() {
        for layout in [
            CollectionPosterLayout::Grid,
            CollectionPosterLayout::Row,
            CollectionPosterLayout::Scatter,
        ] {
            for n in [1usize, 4, 9] {
                let canvas = compose_with(layout, n, &CollectionOverlay::None);
                let frac = lit_fraction(&canvas);
                assert!(frac > 0.9, "{layout:?} n={n}: only {frac} covered");
                for (x, y) in [(2, 2), (597, 2), (2, 800), (597, 800)] {
                    let p = canvas.get_pixel(x, y);
                    assert!(
                        p[0].max(p[1])
                            .max(p[2])
                            > 24,
                        "{layout:?} n={n} ({x},{y})"
                    );
                }
            }
        }
    }

    #[test]
    fn art_without_posters_is_never_flat_black() {
        let canvas = fallback_gradient([0, 0, 0]);
        assert_eq!((canvas.width(), canvas.height()), (PORTRAIT_W, PORTRAIT_H));
        assert!(lit_fraction(&canvas) > 0.99);
        assert_ne!(canvas.get_pixel(10, 10), canvas.get_pixel(10, 890));
    }

    #[test]
    fn the_scrim_darkens_the_overlay_band_but_not_the_poster_field() {
        // A blank text overlay draws nothing but keeps the overlay band (and
        // so the scrim) in play.
        let canvas = compose_with(CollectionPosterLayout::Row, 0, &text_overlay(" "));
        let plain = portrait_gradient([120, 30, 60]);
        assert_eq!(canvas.get_pixel(10, 10), plain.get_pixel(10, 10));
        assert!(canvas.get_pixel(10, 899)[0] < plain.get_pixel(10, 899)[0]);
    }

    #[test]
    fn a_text_overlay_is_centred_in_the_lower_band() {
        let canvas =
            compose_with(CollectionPosterLayout::Row, 0, &text_overlay("Marvel"));
        let white: Vec<(u32, u32)> = canvas
            .enumerate_pixels()
            .filter(|(_, _, p)| p[0] > 240 && p[1] > 240 && p[2] > 240)
            .map(|(x, y, _)| (x, y))
            .collect();
        assert!(!white.is_empty());
        let band_top = (PORTRAIT_H as f32 * BAND_TOP) as u32;
        assert!(
            white
                .iter()
                .all(|(_, y)| *y >= band_top)
        );
        let min_x = white
            .iter()
            .map(|(x, _)| *x)
            .min()
            .unwrap() as i32;
        let max_x = white
            .iter()
            .map(|(x, _)| *x)
            .max()
            .unwrap() as i32;
        assert!(
            ((min_x + max_x) / 2 - 300).abs() < 12,
            "text spans {min_x}..{max_x}"
        );
    }

    fn compose_with_background(background: &RgbaImage) -> RgbaImage {
        compose(Composition {
            layout: CollectionPosterLayout::None,
            background_color: [120, 30, 60],
            seed: None,
            glow: None,
            custom_background: Some(background),
            posters: &[],
            overlay: &CollectionOverlay::None,
            name: "Fallback",
            logo: None,
        })
        .unwrap()
    }

    #[test]
    fn a_wide_background_is_contained_not_cropped() {
        // 1600x900 black card with a red mark at its left edge and a green one
        // at its right edge.
        let card = RgbaImage::from_fn(1600, 900, |x, y| {
            if (700..=800).contains(&y) && (10..40).contains(&x) {
                Rgba([255, 0, 0, 255])
            } else if (700..=800).contains(&y) && (1560..1590).contains(&x) {
                Rgba([0, 255, 0, 255])
            } else {
                Rgba([0, 0, 0, 255])
            }
        });
        let out = compose_with_background(&card);
        assert_eq!((out.width(), out.height()), (PORTRAIT_W, PORTRAIT_H));
        let (mut red_min_x, mut green_max_x) = (u32::MAX, 0u32);
        for (x, _, p) in out.enumerate_pixels() {
            if p[0] > 200 && p[1] < 60 {
                red_min_x = red_min_x.min(x);
            }
            if p[1] > 200 && p[0] < 60 {
                green_max_x = green_max_x.max(x);
            }
        }
        assert!(red_min_x < 30, "left edge cropped: {red_min_x}");
        assert!(green_max_x > 570, "right edge cropped: {green_max_x}");
        // A uniform black border fills above and below with solid black.
        for (x, y) in [(5, 5), (300, 100), (594, 275), (5, 895), (300, 800)] {
            let p = out.get_pixel(x, y);
            assert!(
                p[0].max(p[1])
                    .max(p[2])
                    < 8,
                "({x},{y}) = {p:?}"
            );
        }
    }

    #[test]
    fn a_wide_background_with_a_uniform_border_is_filled_in_its_colour() {
        let navy = RgbaImage::from_fn(1600, 900, |x, y| {
            if (700..900).contains(&x) && (400..500).contains(&y) {
                Rgba([255, 255, 255, 255])
            } else {
                Rgba([10, 20, 90, 255])
            }
        });
        let p = *compose_with_background(&navy).get_pixel(300, 50);
        assert_eq!([p[0], p[1], p[2]], [10, 20, 90]);
    }

    #[test]
    fn a_wide_background_with_busy_edges_gets_a_blurred_backdrop() {
        let busy = RgbaImage::from_fn(1600, 900, |x, y| {
            Rgba([
                (x % 256) as u8,
                (y % 256) as u8,
                ((x / 7 + y / 5) % 256) as u8,
                255,
            ])
        });
        let p = *compose_with_background(&busy).get_pixel(300, 40);
        let brightest = p[0]
            .max(p[1])
            .max(p[2]);
        assert!((10..200).contains(&brightest), "{p:?}");
    }

    #[test]
    fn a_portrait_background_still_covers() {
        let tall = RgbaImage::from_fn(600, 900, |x, _| {
            if x < 50 {
                Rgba([255, 0, 0, 255])
            } else {
                Rgba([0, 0, 255, 255])
            }
        });
        let out = compose_with_background(&tall);
        assert_eq!(out.get_pixel(5, 5)[0], 255);
        assert_eq!(out.get_pixel(595, 895)[2], 255);
    }

    // --- Posters borrowed from child collections ------------------------------

    #[test]
    fn interleave_round_robins_across_sources_and_dedupes() {
        let s = |v: &[&str]| {
            v.iter()
                .map(|x| x.to_string())
                .collect::<Vec<_>>()
        };
        let merged = interleave_paths(
            vec![s(&["a1", "a2", "dup"]), s(&["b1", "dup", "b3"]), s(&["c1"])],
            5,
        );
        assert_eq!(merged, s(&["a1", "b1", "c1", "a2", "dup"]));
    }

    async fn save_movie_with_poster(db: &sqlx::SqlitePool, n: u32) {
        let mut movie = db::Media {
            title: format!("Movie {n}"),
            kind: db::MediaKind::Movie,
            external_ids: db::ExternalIds {
                imdb: db::NonEmptyString::try_new(format!("tt_art_{n}")).ok(),
                ..Default::default()
            },
            ..Default::default()
        };
        movie.set_image(ImageKind::Primary, format!("/posters/{n}.jpg"));
        movie
            .save(db)
            .await
            .unwrap();
    }

    async fn save_collection(
        db: &sqlx::SqlitePool,
        title: &str,
        kind: db::CollectionKind,
        media_kind: db::CollectionMediaKind,
        filter: Option<CollectionFilter>,
    ) -> db::Media {
        let mut collection = db::Media {
            title: title.into(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(kind),
            collection_media_kind: Some(media_kind),
            collection_smart_filter: filter,
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();
        collection
    }

    async fn memory_db() -> sqlx::SqlitePool {
        let db = crate::db::connect("sqlite::memory:", 10_000)
            .await
            .unwrap();
        crate::db::migrate(&db)
            .await
            .unwrap();
        db
    }

    /// A smart parent whose filter is `collection_id in [smart children]` has
    /// no stored members, so upstream finds it no posters; the portrait art
    /// borrows them from its children.
    #[tokio::test]
    async fn a_smart_parent_borrows_posters_from_its_children() {
        let db = memory_db().await;
        for n in 0..4 {
            save_movie_with_poster(&db, n).await;
        }
        let mut children = Vec::new();
        for title in ["Child A", "Child B"] {
            children.push(
                save_collection(
                    &db,
                    title,
                    db::CollectionKind::Smart,
                    db::CollectionMediaKind::Movie,
                    Some(CollectionFilter::default()),
                )
                .await,
            );
        }
        let parent = save_collection(
            &db,
            "Parent",
            db::CollectionKind::Smart,
            db::CollectionMediaKind::Collection,
            Some(CollectionFilter {
                groups: vec![remux_sdks::remux::FilterGroup {
                    rules: vec![remux_sdks::remux::FilterRule::CollectionId {
                        op: remux_sdks::remux::SetOp::In,
                        ids: children
                            .iter()
                            .map(|c| c.id)
                            .collect(),
                    }],
                    ..Default::default()
                }],
                ..Default::default()
            }),
        )
        .await;

        let own = collect_poster_urls(parent.id, &parent, &db, 9, None).await;
        assert!(
            own.is_empty(),
            "upstream finds a smart parent no posters: {own:?}"
        );
        let urls = with_borrowed_posters(own, &parent, &db, 9).await;
        assert_eq!(urls.len(), 4, "{urls:?}");
        let unique: HashSet<_> = urls
            .iter()
            .collect();
        assert_eq!(unique.len(), urls.len());
    }

    /// A collection that already finds its own posters is left alone.
    #[tokio::test]
    async fn a_collection_with_its_own_posters_borrows_nothing() {
        let db = memory_db().await;
        for n in 0..3 {
            save_movie_with_poster(&db, n).await;
        }
        let smart = save_collection(
            &db,
            "Plain Smart",
            db::CollectionKind::Smart,
            db::CollectionMediaKind::Movie,
            Some(CollectionFilter::default()),
        )
        .await;
        let own = collect_poster_urls(smart.id, &smart, &db, 3, None).await;
        assert_eq!(own.len(), 3, "{own:?}");
        assert_eq!(
            with_borrowed_posters(own.clone(), &smart, &db, 3).await,
            own
        );
        assert!(child_collections_filter(&smart).is_none());
    }

    // --- Listings and image requests ------------------------------------------

    const LANDSCAPE: (u32, u32) = (960, 540);
    const PORTRAIT: (u32, u32) = (600, 900);

    async fn test_server() -> (TestServer, TestGuard, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let (server, guard) =
            crate::integration_test::new_test_server_with_config(crate::Config {
                database_url: Some("sqlite::memory:".into()),
                data_dir: dir
                    .path()
                    .to_path_buf(),
                torrent_http_port: None,
                torrent_peer_port: None,
                disable_dht: true,
                disable_startup_tasks: true,
                ..Default::default()
            })
            .await
            .unwrap();
        (server, guard, dir)
    }

    /// Log in as the seeded user from a client reporting `client`, returning
    /// `(user_id, Authorization header value)`.
    async fn login_as(server: &TestServer, client: &str) -> (String, String) {
        let device_id = format!("dev-{}", client.replace(' ', "-"));
        let base = format!(
            "MediaBrowser Client=\"{client}\", Device=\"Test\", DeviceId=\"{device_id}\", Version=\"1.0.0\""
        );
        let body: Value = server
            .post("/users/authenticatebyname")
            .add_header(AUTHORIZATION, HeaderValue::from_str(&base).unwrap())
            .json(&json!({ "Username": "test", "Pw": "test" }))
            .await
            .json();
        let token = body["AccessToken"]
            .as_str()
            .unwrap();
        let user_id = body["User"]["Id"]
            .as_str()
            .unwrap()
            .to_string();
        (user_id, format!("{base}, Token=\"{token}\""))
    }

    async fn insert_collection(
        db: &sqlx::SqlitePool,
        title: &str,
        group: bool,
        config: Option<CollectionImageConfig>,
    ) -> db::Media {
        let now = chrono::Utc::now().naive_utc();
        let mut collection = db::Media {
            title: title.to_string(),
            kind: db::MediaKind::Collection,
            collection_kind: Some(if group {
                db::CollectionKind::Manual
            } else {
                db::CollectionKind::Smart
            }),
            collection_media_kind: Some(if group {
                db::CollectionMediaKind::Collection
            } else {
                db::CollectionMediaKind::Series
            }),
            collection_image_config: config,
            created_at: now,
            updated_at: now,
            ..Default::default()
        };
        collection
            .save(db)
            .await
            .unwrap();
        collection
    }

    /// A group container with one child collection (the child is what
    /// `/items?parentId=` lists, like a BoxSet inside a library).
    async fn group_with_child(
        db: &sqlx::SqlitePool,
        child_config: Option<CollectionImageConfig>,
    ) -> (db::Media, db::Media) {
        let group = insert_collection(db, "Streaming", true, None).await;
        let child = insert_collection(db, "Netflix", false, child_config).await;
        db::Media::set_parent_id(db, &[child.id], Some(group.id))
            .await
            .unwrap();
        (group, child)
    }

    /// The listed child's `(Primary tag, Thumb tag, PrimaryImageAspectRatio)`.
    async fn list_child(
        server: &TestServer,
        user_id: &str,
        auth: &str,
        group: Uuid,
    ) -> (String, String, f64) {
        let body: Value = server
            .get(&format!("/users/{user_id}/items"))
            .add_header(AUTHORIZATION, HeaderValue::from_str(auth).unwrap())
            .add_query_param("parentId", group.to_string())
            .await
            .json();
        let item = &body["Items"][0];
        (
            item["ImageTags"]["Primary"]
                .as_str()
                .unwrap()
                .to_string(),
            item["ImageTags"]["Thumb"]
                .as_str()
                .unwrap()
                .to_string(),
            item["PrimaryImageAspectRatio"]
                .as_f64()
                .unwrap(),
        )
    }

    /// `GET /items/{id}/images/{kind}[?tag=]` -> `(content type, decoded size)`.
    async fn get_image(
        server: &TestServer,
        id: Uuid,
        kind: &str,
        tag: Option<&str>,
    ) -> (String, (u32, u32)) {
        let mut request = server.get(&format!("/items/{id}/images/{kind}"));
        if let Some(tag) = tag {
            request = request.add_query_param("tag", tag);
        }
        let response = request.await;
        let content_type = response
            .header("content-type")
            .to_str()
            .unwrap()
            .to_string();
        let img = image::load_from_memory(&response.as_bytes()).unwrap();
        (content_type, (img.width(), img.height()))
    }

    #[tokio::test]
    async fn generated_collection_art_is_portrait_only_for_moonfin() {
        let (server, guard, _dir) = test_server().await;
        let db = &guard
            .0
            .db;
        let (group, child) = group_with_child(db, None).await;
        let (moonfin_user, moonfin) = login_as(&server, "Moonfin for Android").await;
        let (web_user, web) = login_as(&server, "Jellyfin Web").await;
        let (swift_user, swift) = login_as(&server, "Swiftfin iOS").await;

        // --- Before anything has been generated (no media_images row yet) ---
        let (m_primary, m_thumb, m_ratio) =
            list_child(&server, &moonfin_user, &moonfin, group.id).await;
        assert!(m_primary.starts_with("portrait-"), "{m_primary}");
        assert!((m_ratio - 2.0 / 3.0).abs() < 0.001, "{m_ratio}");
        assert!(!m_thumb.starts_with("portrait-"));

        let mut stock = Vec::new();
        for (user, auth) in [(&web_user, &web), (&swift_user, &swift)] {
            let (primary, thumb, ratio) =
                list_child(&server, user, auth, group.id).await;
            // Exactly what upstream lists: the synthetic `<id>-<ts>` tag, 16:9.
            assert!(
                primary.starts_with(
                    &child
                        .id
                        .to_string()
                ),
                "{primary}"
            );
            assert!((ratio - 16.0 / 9.0).abs() < 0.001, "{ratio}");
            stock.push((primary, thumb));
        }
        assert_eq!(stock[0], stock[1], "every stock client sees identical tags");
        let (stock_primary, stock_thumb) = stock[0].clone();
        assert_eq!(m_primary, portrait_tag(&stock_primary));
        assert_eq!(m_thumb, stock_thumb);

        // --- Image requests (unauthenticated: the shape is chosen by tag) ---
        let (content_type, size) =
            get_image(&server, child.id, "primary", Some(&m_primary)).await;
        assert_eq!((content_type.as_str(), size), ("image/jpeg", PORTRAIT));
        for tag in [Some(stock_primary.as_str()), None, Some("whatever")] {
            let (content_type, size) =
                get_image(&server, child.id, "primary", tag).await;
            assert_eq!(
                (content_type.as_str(), size),
                ("image/jpeg", LANDSCAPE),
                "{tag:?}"
            );
        }
        for tag in [Some(m_thumb.as_str()), None] {
            let (_, size) = get_image(&server, child.id, "thumb", tag).await;
            assert_eq!(size, LANDSCAPE, "Thumb is always wide: {tag:?}");
        }

        // --- After generation: a row exists, stock clients are still wide ---
        let (m_primary2, m_thumb2, m_ratio2) =
            list_child(&server, &moonfin_user, &moonfin, group.id).await;
        let (w_primary2, w_thumb2, w_ratio2) =
            list_child(&server, &web_user, &web, group.id).await;
        assert!((m_ratio2 - 2.0 / 3.0).abs() < 0.001);
        assert!((w_ratio2 - 16.0 / 9.0).abs() < 0.001, "{w_ratio2}");
        assert!(!w_primary2.starts_with("portrait-"));
        assert_eq!(m_primary2, portrait_tag(&w_primary2));
        assert_eq!(m_thumb2, w_thumb2);
        for (kind, tag, expected) in [
            ("primary", m_primary2.as_str(), PORTRAIT),
            ("primary", w_primary2.as_str(), LANDSCAPE),
            ("thumb", w_thumb2.as_str(), LANDSCAPE),
        ] {
            let (_, size) = get_image(&server, child.id, kind, Some(tag)).await;
            assert_eq!(size, expected, "{kind} {tag}");
        }

        // --- Regeneration changes the tags in both shapes, and the portrait
        // render goes with the landscape one ---
        let data_dir = &guard
            .0
            .config
            .data_dir;
        let portrait_file =
            ImageService::image_path(data_dir, child.id, PORTRAIT_STEM, "jpg");
        assert!(portrait_file.exists());
        ImageService::invalidate_collection_image(data_dir, child.id, db)
            .await
            .unwrap();
        assert!(!portrait_file.exists());
        get_image(&server, child.id, "primary", None).await;
        let (m_primary3, ..) =
            list_child(&server, &moonfin_user, &moonfin, group.id).await;
        let (w_primary3, ..) = list_child(&server, &web_user, &web, group.id).await;
        assert_ne!(m_primary3, m_primary2);
        assert_ne!(w_primary3, w_primary2);
        let (_, size) =
            get_image(&server, child.id, "primary", Some(&m_primary3)).await;
        assert_eq!(size, PORTRAIT);
    }

    #[tokio::test]
    async fn uploaded_collection_art_is_served_unchanged_to_every_client() {
        let (server, guard, _dir) = test_server().await;
        let db = &guard
            .0
            .db;
        let data_dir = &guard
            .0
            .config
            .data_dir;
        let (group, child) = group_with_child(db, None).await;
        let (moonfin_user, moonfin) = login_as(&server, "Moonfin for Android TV").await;
        let (web_user, web) = login_as(&server, "Jellyfin Web").await;

        // The user's own 300x450 poster.
        let mut buf = Vec::new();
        DynamicImage::ImageRgb8(RgbImage::from_pixel(300, 450, Rgb([10, 200, 30])))
            .write_to(&mut Cursor::new(&mut buf), ImageFormat::Jpeg)
            .unwrap();
        ImageService::save_image(data_dir, child.id, ImageKind::Primary, &buf, db)
            .await
            .unwrap();
        let stored = db::MediaImage::get_for_media(db, &child.id)
            .await
            .unwrap()
            .primary
            .remove(0);

        let (m_primary, m_thumb, m_ratio) =
            list_child(&server, &moonfin_user, &moonfin, group.id).await;
        let (w_primary, w_thumb, w_ratio) =
            list_child(&server, &web_user, &web, group.id).await;
        assert_eq!(
            m_primary,
            stored
                .id
                .to_string()
        );
        assert_eq!(m_primary, w_primary, "same tag for every client");
        assert_eq!(m_thumb, w_thumb);
        assert!((m_ratio - 300.0 / 450.0).abs() < 0.001, "real aspect ratio");
        assert_eq!(m_ratio, w_ratio);

        // Even a portrait-selecting tag cannot reshape or regenerate it.
        for (kind, tag) in [
            ("primary", Some(m_primary.as_str())),
            ("primary", Some("portrait-anything")),
            ("primary", None),
            ("thumb", Some(m_thumb.as_str())),
        ] {
            let (_, size) = get_image(&server, child.id, kind, tag).await;
            assert_eq!(size, (300, 450), "{kind} {tag:?}");
        }
        assert!(
            !ImageService::image_path(data_dir, child.id, PORTRAIT_STEM, "jpg")
                .exists()
        );
    }

    /// A Duotone cover of a group container's member is portrait in upstream
    /// already: Moonfin gets exactly that image and the stock tag.
    #[tokio::test]
    async fn art_that_is_portrait_already_is_left_as_upstream_drew_it() {
        let (server, guard, _dir) = test_server().await;
        let db = &guard
            .0
            .db;
        let duotone = CollectionImageConfig {
            layout: CollectionPosterLayout::Duotone,
            overlay: CollectionOverlay::None,
            background_color: None,
        };
        let (group, child) = group_with_child(db, Some(duotone)).await;
        let (moonfin_user, moonfin) = login_as(&server, "Moonfin for iOS").await;
        let (web_user, web) = login_as(&server, "Jellyfin Web").await;

        // Generate the cover, as the first image request does.
        let (_, size) = get_image(&server, child.id, "primary", None).await;
        assert_eq!(size, PORTRAIT);

        let moonfin_listing =
            list_child(&server, &moonfin_user, &moonfin, group.id).await;
        let web_listing = list_child(&server, &web_user, &web, group.id).await;
        assert_eq!(moonfin_listing, web_listing);
        assert!((moonfin_listing.2 - 2.0 / 3.0).abs() < 0.001);
        assert!(
            !moonfin_listing
                .0
                .starts_with("portrait-")
        );
        assert!(
            !ImageService::image_path(
                &guard
                    .0
                    .config
                    .data_dir,
                child.id,
                PORTRAIT_STEM,
                "jpg"
            )
            .exists()
        );
    }

    /// The tile a collection gets from each endpoint Moonfin-Core 3.1.1 builds
    /// collection and library tiles from: `(id, Primary tag, aspect ratio)`.
    async fn tile(
        server: &TestServer,
        auth: &str,
        path: &str,
        query: &[(&str, &str)],
        name: &str,
    ) -> (Uuid, String, f64) {
        let body: Value = server
            .get(path)
            .add_header(AUTHORIZATION, HeaderValue::from_str(auth).unwrap())
            .add_query_params(query)
            .await
            .json();
        let list = body
            .get("Items")
            .or_else(|| body.get("SearchHints"))
            .unwrap_or(&body)
            .as_array()
            .unwrap_or_else(|| panic!("{path}: {body}"));
        let item = list
            .iter()
            .find(|item| item["Name"] == name)
            .unwrap_or_else(|| panic!("{path}: no {name} in {body}"));
        // The `PrimaryImageTag` fallback is lenient parsing only; no test here
        // exercises search hints.
        let tag = item["ImageTags"]["Primary"]
            .as_str()
            .or_else(|| item["PrimaryImageTag"].as_str())
            .unwrap()
            .to_string();
        let ratio = item["PrimaryImageAspectRatio"]
            .as_f64()
            .unwrap_or(f64::NAN);
        (
            item["Id"]
                .as_str()
                .unwrap()
                .parse()
                .unwrap(),
            tag,
            ratio,
        )
    }

    #[tokio::test]
    async fn moonfin_gets_portrait_tiles_from_every_listing_it_renders_them_from() {
        let (server, guard, _dir) = test_server().await;
        let db = &guard
            .0
            .db;
        // The seeded "Collections" library is what `/UserViews`, the per-user views
        // route and a boxset item listing all find.
        let (_group, _child) = group_with_child(db, None).await;
        let (moonfin_user, moonfin) = login_as(&server, "Moonfin for tvOS").await;
        let (web_user, web) = login_as(&server, "Jellyfin Web").await;

        let search = vec![("recursive", "true"), ("includeItemTypes", "BoxSet")];
        let m_views = format!("/users/{moonfin_user}/views");
        let w_views = format!("/users/{web_user}/views");
        let cases: Vec<(String, String, &str, Vec<(&str, &str)>)> = vec![
            (
                "/userviews".into(),
                "/userviews".into(),
                "Collections",
                vec![],
            ),
            (m_views, w_views, "Collections", vec![]),
            ("/items".into(), "/items".into(), "Collections", search),
        ];
        for (moonfin_path, web_path, name, query) in &cases {
            let (id, m_tag, m_ratio) =
                tile(&server, &moonfin, moonfin_path, query, name).await;
            assert!(m_tag.starts_with("portrait-"), "{moonfin_path}: {m_tag}");
            if !m_ratio.is_nan() {
                assert!(
                    (m_ratio - 2.0 / 3.0).abs() < 0.001,
                    "{moonfin_path}: {m_ratio}"
                );
            }
            // A stock client sees what upstream lists: the stock tag, wide.
            let (_, w_tag, w_ratio) = tile(&server, &web, web_path, query, name).await;
            assert_eq!(m_tag, portrait_tag(&w_tag), "{web_path}");
            assert!(!is_portrait_tag(&w_tag), "{web_path}");
            if !w_ratio.is_nan() {
                assert!(
                    (w_ratio - 16.0 / 9.0).abs() < 0.001,
                    "{web_path}: {w_ratio}"
                );
            }

            // The tag is served as 600x900.
            let (_, size) = get_image(&server, id, "primary", Some(&m_tag)).await;
            assert_eq!(size, PORTRAIT, "{moonfin_path}");
        }
    }
}
