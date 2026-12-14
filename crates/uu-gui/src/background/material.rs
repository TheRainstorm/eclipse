//! The launcher paints one cover image under both navigation and content.
use eframe::egui::{self, Rect, Vec2};

pub(super) fn cover_uv(source: Vec2, rect: Rect) -> Rect {
    let scale = (rect.width() / source.x).max(rect.height() / source.y);
    Rect::from_center_size(egui::pos2(0.5, 0.5), rect.size() / (source * scale))
}

#[cfg(test)]
impl super::Background {
    pub(crate) fn generated_wallpaper(&mut self, ctx: &egui::Context) {
        use crate::wallpapers::{Original, Thumbnail};
        use egui::Color32;
        let (width, height) = (960, 640);
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            let u = x as f32 / width as f32;
            let v = y as f32 / height as f32;
            let sky =
                Color32::from_rgb(79, 172, 235).lerp_to_gamma(Color32::from_rgb(214, 242, 255), v);
            let cloud = ((u * 13. + v * 4.).sin() * 1.2 + 0.06 - v).clamp(0., 1.);
            let mut c = sky.lerp_to_gamma(Color32::from_rgb(255, 237, 211), cloud * 0.8);
            for (i, color) in [
                [147, 207, 236],
                [88, 181, 219],
                [50, 139, 191],
                [34, 99, 159],
            ]
            .into_iter()
            .enumerate()
            {
                let n = i as f32;
                let ridge = 0.53
                    + n * 0.11
                    + (u * 7. + n * 2.).sin() * 0.08
                    + (u * 16. - n * 3.).sin() * 0.04;
                if v > ridge {
                    c = Color32::from_rgb(color[0], color[1], color[2]);
                }
            }
            image::Rgba(c.to_array())
        });
        self.enabled = true;
        self.set(
            Thumbnail {
                device_id: "fixture".into(),
                url: self.source.clone(),
                width,
                height,
                rgba: image.into_raw(),
                encoded: Vec::new(),
                original: Original {
                    width,
                    height,
                    format: image::ImageFormat::Png,
                },
            },
            ctx,
            false,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn wallpaper_uses_centered_cover_even_after_rotation() {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::splat(800.));
        let landscape = cover_uv(egui::vec2(1600., 800.), screen);
        let portrait = cover_uv(egui::vec2(800., 1600.), screen);
        assert_eq!(landscape.size(), egui::vec2(0.5, 1.));
        assert_eq!(portrait.size(), egui::vec2(1., 0.5));
        assert_eq!(landscape.center(), egui::pos2(0.5, 0.5));
        assert_eq!(portrait.center(), landscape.center());
    }
}
