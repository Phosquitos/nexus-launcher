//! One inset contour, rather than four independently scaled and blended rails.
use slint::{Image, Rgba8Pixel, SharedPixelBuffer};

pub(crate) fn outline(width: f32, height: f32, left: f32, right: f32, scale: f32) -> Image {
    if width <= 0. || height <= 0. {
        return Image::default();
    }
    // Bound the texture on very wide displays. Keep geometry in logical pixels.
    let scale = scale.min(2.).min(4096. / width);
    let w = (width * scale).round().max(1.) as u32;
    let h = (height * scale).round().max(1.) as u32;
    let mut buffer = SharedPixelBuffer::<Rgba8Pixel>::new(w, h);
    let dx = width / w as f32;
    let norm_l = height / height.hypot(left);
    let norm_r = height / height.hypot(right);
    for (row, pixels) in buffer
        .make_mut_slice()
        .chunks_exact_mut(w as usize)
        .enumerate()
    {
        let t = (row as f32 + 0.5) / h as f32;
        let x0 = left * (1. - t);
        let x1 = width - right * t;
        let vertical = height * t.min(1. - t);
        for (col, pixel) in pixels.iter_mut().enumerate() {
            let x = (col as f32 + 0.5) * dx;
            let side = ((x - x0) * norm_l).min((x1 - x) * norm_r);
            if side < -1. || side.min(vertical) > 16. {
                continue;
            }
            // Rounded intersection of the two nearest half-planes. Each pixel
            // is shaded exactly once, including at the four joins.
            let d = if side < 6. && vertical < 6. {
                6. - (6. - side).hypot(6. - vertical)
            } else {
                side.min(vertical)
            };
            // A narrow contrast lip outside the single pale crest helps white
            // covers. Inside, both lobes fade monotonically to transparent.
            let light = ((d - 0.9) * scale + 0.5).clamp(0., 1.);
            let fall = (d - 2.).max(0.).powi(2);
            let halo = 0.69 * (-fall / 1.6).exp() + 0.26 * (-fall / 42.).exp();
            let white = light * halo;
            let alpha = white + (1. - light) * 0.68 * (d * scale + 0.5).clamp(0., 1.);
            if alpha > 0.002 {
                let channel = |value: f32| (14. + (value - 14.) * white / alpha).round() as u8;
                *pixel = Rgba8Pixel {
                    r: channel(241.),
                    g: channel(244.),
                    b: channel(248.),
                    a: (alpha * 255.).round() as u8,
                };
            }
        }
    }
    Image::from_rgba8(buffer)
}

#[test]
fn panorama_outline_has_one_crest_and_no_overbright_corners() {
    for (width, height, left, right) in [(704., 420., 72., 72.), (185., 106., 0., 0.)] {
        for scale in [1., 1.25] {
            let mask = outline(width, height, left, right, scale)
                .to_rgba8()
                .unwrap();
            let w = mask.width() as usize;
            let h = mask.height() as usize;
            let luminance = |pixel: &Rgba8Pixel| u32::from(pixel.g) * u32::from(pixel.a) / 255;
            let top = mask
                .as_slice()
                .chunks_exact(w)
                .take(h / 2)
                .map(|row| luminance(&row[w / 2]))
                .collect::<Vec<_>>();
            let peak = *top.iter().max().unwrap();
            assert!(peak > 205 && top.last() == Some(&0));
            let crest = top.iter().position(|&v| v == peak).unwrap();
            assert!(top[..=crest].windows(2).all(|p| p[0] <= p[1]));
            assert!(top[crest..].windows(2).all(|p| p[0] >= p[1]));
            assert!(mask.as_slice().iter().all(|p| luminance(p) <= peak + 1));
        }
    }
}
