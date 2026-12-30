//! Native Steam grid artwork. No browser, account, title matching or Steam writes.
use crate::{images, steam_install::Artwork};
use image::{
    imageops::{self, FilterType},
    ColorType, ImageEncoder, Rgba, RgbaImage,
};
use serde_json::Value;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const PORTRAIT: (u32, u32) = (600, 900);
const WIDE: (u32, u32) = (1280, 720);
const ICON: u32 = 256;
const BUNDLED: &[u8] = include_bytes!("../assets/icon.png");
const FILE_CAP: usize = 4 * 1024 * 1024;

fn rgba((w, h, pixels): (u32, u32, Vec<u8>)) -> Option<RgbaImage> {
    RgbaImage::from_raw(w, h, pixels)
}

fn render(source: &RgbaImage, (width, height): (u32, u32), branded: bool) -> RgbaImage {
    // Opaque art filling the canvas entirely hides the blurred background.
    if !branded
        && source.width() * height == source.height() * width
        && source.pixels().all(|pixel| pixel[3] == 255)
    {
        return imageops::resize(source, width, height, FilterType::Triangle);
    }
    let mut canvas = RgbaImage::from_fn(width, height, |x, y| {
        let distance = ((x as f32 / width as f32 - 0.5).powi(2)
            + (y as f32 / height as f32 - 0.3).powi(2))
        .sqrt();
        let light = (1.0 - 1.45 * distance).clamp(0.0, 1.0);
        Rgba([
            20 + (6.0 * light) as u8,
            28 + (34.0 * light) as u8,
            36 + (13.0 * light) as u8,
            255,
        ])
    });
    if !branded {
        let mut background = image::DynamicImage::ImageRgba8(source.clone())
            .resize_to_fill(width / 6, height / 6, FilterType::Triangle)
            .blur(5.0)
            .to_rgba8();
        for pixel in background.pixels_mut() {
            pixel.0[3] = pixel.0[3] / 3;
        }
        imageops::overlay(
            &mut canvas,
            &imageops::resize(&background, width, height, FilterType::Triangle),
            0,
            0,
        );
    }
    let bounds = if branded {
        let edge = if width < height { 280 } else { 220 };
        (edge, edge)
    } else {
        (width, height)
    };
    let art = image::DynamicImage::ImageRgba8(source.clone())
        .resize(bounds.0, bounds.1, FilterType::Triangle)
        .to_rgba8();
    imageops::overlay(
        &mut canvas,
        &art,
        ((width - art.width()) / 2).into(),
        ((height - art.height()) / 2).into(),
    );
    canvas
}

fn png(image: &RgbaImage) -> Option<Vec<u8>> {
    let mut bytes = Vec::new();
    image::codecs::png::PngEncoder::new(&mut bytes)
        .write_image(
            image.as_raw(),
            image.width(),
            image.height(),
            ColorType::Rgba8.into(),
        )
        .ok()?;
    (bytes.len() <= FILE_CAP).then_some(bytes)
}

fn icon(source: &RgbaImage) -> Option<Vec<u8>> {
    let square = image::DynamicImage::ImageRgba8(source.clone())
        .resize_to_fill(ICON, ICON, FilterType::Triangle)
        .to_rgba8();
    png(&square)
}

#[cfg(test)]
pub(super) fn prepare(game: Option<&Value>, fallback: &[u8], cancelled: &AtomicBool) -> Artwork {
    let deadline = Instant::now() + Duration::from_millis(1200);
    prepare_with(game, fallback, cancelled, |url| {
        images::shortcut_pixels(url, deadline)
    })
}

pub(super) fn for_profile(
    profile: &std::path::Path,
    game: Option<&Value>,
    cancelled: &AtomicBool,
) -> Artwork {
    // One network budget across every optional graphic, including redirects.
    // Cached and embedded art remain available after the budget runs out.
    let deadline = Instant::now() + Duration::from_millis(1200);
    prepare_with(game, BUNDLED, cancelled, |url| {
        images::cached_shortcut_pixels(profile, url)
            .or_else(|| images::shortcut_pixels(url, deadline))
    })
}

fn prepare_with(
    game: Option<&Value>,
    fallback: &[u8],
    cancelled: &AtomicBool,
    load: impl Fn(&str) -> Option<(u32, u32, Vec<u8>)> + Sync,
) -> Artwork {
    let read = |url: &str| {
        if cancelled.load(Ordering::Acquire) {
            None
        } else {
            load(url).and_then(rgba)
        }
    };
    let fallback_image = || {
        images::decode_bytes(fallback)
            .ok()
            .and_then(rgba)
            .or_else(|| images::decode_bytes(BUNDLED).ok().and_then(rgba))
    };
    let first = |keys: &[&str]| -> Option<RgbaImage> {
        game.and_then(|game| {
            keys.iter()
                .filter_map(|key| game[*key].as_str())
                .find_map(&read)
        })
    };
    // Overlap an independent hero fetch/render with the portrait and icon.
    // Keep ownership scoped to this request, including on cancellation.
    std::thread::scope(|scope| {
        let hero = std::thread::Builder::new().spawn_scoped(scope, || {
            let hero = first(&["heroUrl"])?;
            if cancelled.load(Ordering::Acquire) {
                return None;
            }
            png(&render(&hero, WIDE, false))
        });
        let poster = first(&["coverUrl", "coverDataUrl", "posterUrl"]);
        let square = first(&["squareUrl"]);
        if cancelled.load(Ordering::Acquire) {
            return Artwork::default();
        }
        let fallback = if poster.is_none() && square.is_none() {
            fallback_image()
        } else {
            None
        };
        let cover = poster.as_ref().or(square.as_ref()).or(fallback.as_ref());
        let branded = game.is_none();
        // A missing hero still gets the proper wide canvas, never a stretched portrait.
        let icon = square.as_ref().or(cover).and_then(icon);
        let portrait = cover.and_then(|cover| png(&render(cover, PORTRAIT, branded)));
        let wide = hero
            .ok()
            .and_then(|worker| worker.join().ok())
            .flatten()
            .or_else(|| {
                if cancelled.load(Ordering::Acquire) {
                    return None;
                }
                cover.and_then(|source| png(&render(source, WIDE, branded)))
            });
        Artwork {
            cover: portrait,
            wide,
            icon,
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use serde_json::json;

    fn solid(width: u32, height: u32, color: [u8; 4]) -> String {
        let art = png(&RgbaImage::from_pixel(width, height, Rgba(color))).unwrap();
        format!("data:image/png;base64,{}", STANDARD.encode(art))
    }
    fn decoded(bytes: Option<Vec<u8>>) -> RgbaImage {
        image::load_from_memory(&bytes.unwrap()).unwrap().to_rgba8()
    }
    #[test]
    fn shortcut_art_only_reuses_exact_full_size_cached_sources() {
        let (_root, profile) = crate::surface_cache::test_profile();
        let url = "https://store-images.s-microsoft.com/image/poster";
        let data = [1, 0, 0, 0, 1, 0, 0, 0, 90, 10, 20, 255];
        crate::surface_cache::write(&profile, "shelf-art", url, 64, &data).unwrap();
        assert!(images::cached_shortcut_pixels(&profile, url).is_none());
        crate::surface_cache::write(&profile, "art", url, 24, &data).unwrap();
        assert_eq!(
            images::cached_shortcut_pixels(&profile, url),
            Some((1, 1, vec![90, 10, 20, 255]))
        );
        assert!(images::cached_shortcut_pixels(&profile, &format!("{url}2")).is_none());
    }
    #[test]
    fn cancelled_art_never_starts_fetches() {
        let saved = json!({"coverUrl":"cover","heroUrl":"hero"});
        let art = prepare_with(Some(&saved), BUNDLED, &AtomicBool::new(true), |_| {
            panic!("cancelled")
        });
        assert!(art.cover.is_none() && art.wide.is_none() && art.icon.is_none());
    }
    #[test]
    fn expired_budget_skips_remote_but_allows_embedded_art() {
        let past = Instant::now() - Duration::from_secs(1);
        assert!(
            images::shortcut_pixels("https://store-images.s-microsoft.com/image/poster", past)
                .is_none()
        );
        let local = solid(2, 1, [1, 2, 3, 255]);
        assert_eq!(images::shortcut_pixels(&local, past).unwrap().0, 2);
    }
    #[test]
    fn steam_artwork_uses_saved_cover_and_separate_hero_without_stretching() {
        let game = json!({"coverUrl":"file:///not-an-artwork-source","coverDataUrl":solid(800,400,[222,30,40,255]),"heroUrl":solid(800,450,[12,55,222,255])});
        let art = prepare(Some(&game), BUNDLED, &AtomicBool::new(false));
        let cover = decoded(art.cover);
        let wide = decoded(art.wide);
        assert_eq!(cover.dimensions(), PORTRAIT);
        assert_eq!(wide.dimensions(), WIDE);
        assert_eq!(cover.get_pixel(300, 450).0, [222, 30, 40, 255]);
        assert_ne!(
            cover.get_pixel(300, 120).0,
            [222, 30, 40, 255],
            "Landscape cover fits inside the portrait without stretching"
        );
        assert_eq!(wide.get_pixel(640, 360).0, [12, 55, 222, 255]);
        assert_eq!(wide.get_pixel(1, 1).0, [12, 55, 222, 255]);
    }
    #[test]
    fn steam_artwork_missing_sources_and_bad_fallback_use_bundled_nexus() {
        let game = json!({"coverUrl":"http://127.0.0.1/rejected","heroUrl":"file:///rejected"});
        for game in [Some(&game), None] {
            let art = prepare(game, b"not a png", &AtomicBool::new(false));
            assert_eq!(decoded(art.cover).dimensions(), PORTRAIT);
            assert_eq!(decoded(art.wide).dimensions(), WIDE);
        }
    }
    #[test]
    fn steam_artwork_uses_saved_store_poster_and_square_key_art() {
        let game = json!({
            "posterUrl": solid(720,1080,[20,140,60,255]),
            "squareUrl": solid(600,600,[140,20,60,255]),
        });
        let art = prepare(Some(&game), BUNDLED, &AtomicBool::new(false));
        let cover = decoded(art.cover);
        let wide = decoded(art.wide);
        let icon = decoded(art.icon);
        assert_eq!(cover.dimensions(), PORTRAIT);
        assert_eq!(cover.get_pixel(300, 450).0, [20, 140, 60, 255]);
        assert_eq!(wide.get_pixel(640, 360).0, [20, 140, 60, 255]);
        assert_eq!(icon.dimensions(), (ICON, ICON));
        assert_eq!(icon.get_pixel(ICON / 2, ICON / 2).0, [140, 20, 60, 255]);
    }
    #[test]
    fn steam_artwork_without_store_art_keeps_the_bundled_icon_shape() {
        let art = prepare(
            Some(&json!({"title":"Local game"})),
            BUNDLED,
            &AtomicBool::new(false),
        );
        let icon = decoded(art.icon);
        assert_eq!(icon.dimensions(), (ICON, ICON));
    }
}
