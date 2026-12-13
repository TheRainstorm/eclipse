//! Static wallpaper treatment for the launcher. No framebuffer readback.
use super::Background;
use eframe::egui::{self, Color32, Rect, TextureHandle, Vec2};

const BLUR_SIDE: u32 = 192;

pub(super) fn cover_uv(source: Vec2, rect: Rect) -> Rect {
    let scale = (rect.width() / source.x).max(rect.height() / source.y);
    Rect::from_center_size(egui::pos2(0.5, 0.5), rect.size() / (source * scale))
}

// Bound both the source reads and the blur independent of wallpaper resolution.
// This runs once on replacement. Resizes reuse the original texture's crop.
fn blurred(width: u32, height: u32, rgba: &[u8]) -> egui::ColorImage {
    let side = width.max(height).max(BLUR_SIDE);
    let w = (width * BLUR_SIDE / side).max(1);
    let h = (height * BLUR_SIDE / side).max(1);
    let small = image::RgbaImage::from_fn(w, h, |x, y| {
        let offset = ((y * height / h) * width + x * width / w) as usize * 4;
        image::Rgba(rgba[offset..offset + 4].try_into().unwrap())
    });
    let blurred = image::imageops::fast_blur(&small, 4.);
    egui::ColorImage::from_rgba_unmultiplied([w as usize, h as usize], &blurred)
}

pub(super) fn upload(ctx: &egui::Context, image: &crate::wallpapers::Thumbnail) -> TextureHandle {
    ctx.load_texture(
        "workspace-frosted",
        blurred(image.width, image.height, &image.rgba),
        egui::TextureOptions::LINEAR,
    )
}

impl Background {
    pub(crate) fn paint_title_material(&self, ui: &egui::Ui, bar: Rect) {
        let (Some(image), Some(blur)) = (&self.texture, &self.frosted) else {
            return;
        };
        let viewport = ui.ctx().screen_rect();
        let painter = ui.painter().with_clip_rect(bar);
        painter.image(
            blur.id(),
            viewport,
            cover_uv(image.size_vec2(), viewport),
            Color32::WHITE,
        );
        let color = crate::theme::palette(ui.visuals()).card;
        let opacity = if ui.visuals().dark_mode { 215 } else { 196 };
        painter.rect_filled(
            bar,
            0.,
            Color32::from_rgba_unmultiplied(color.r(), color.g(), color.b(), opacity),
        );
    }

    #[cfg(test)]
    pub(crate) fn generated_wallpaper(&mut self, ctx: &egui::Context) {
        use crate::wallpapers::{Original, Thumbnail};
        let (width, height) = (960, 640);
        let image = image::RgbaImage::from_fn(width, height, |x, y| {
            let u = x as f32 / width as f32;
            let v = y as f32 / height as f32;
            let sky = Color32::from_rgb(79, 172, 235).lerp_to_gamma(Color32::from_rgb(214, 242, 255), v);
            let cloud = ((u * 13. + v * 4.).sin() * 1.2 + 0.06 - v).clamp(0., 1.);
            let mut c = sky.lerp_to_gamma(Color32::from_rgb(255, 237, 211), cloud * 0.8);
            for (i, color) in [[147, 207, 236], [88, 181, 219], [50, 139, 191], [34, 99, 159]]
                .into_iter()
                .enumerate()
            {
                let n = i as f32;
                let ridge =
                    0.53 + n * 0.11 + (u * 7. + n * 2.).sin() * 0.08 + (u * 16. - n * 3.).sin() * 0.04;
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
    fn blur_is_bounded_softens_edges_and_does_not_change_the_source() {
        let source = image::RgbaImage::from_fn(960, 480, |x, _| {
            let v = if x < 480 { 0 } else { 255 };
            image::Rgba([v, v, v, 255])
        });
        let result = blurred(960, 480, &source);
        assert_eq!(result.size, [192, 96]);
        assert_eq!(source.get_pixel(480, 0)[0], 255);
        assert!(result[(95, 48)].r() > 0 && result[(96, 48)].r() < 255);
        assert_eq!(blurred(1, 1, &[32, 64, 96, 255]).size, [1, 1]);
    }

    #[test]
    fn title_and_background_use_centered_cover_even_after_rotation() {
        let screen = Rect::from_min_size(egui::Pos2::ZERO, Vec2::splat(800.));
        let landscape = cover_uv(egui::vec2(1600., 800.), screen);
        let portrait = cover_uv(egui::vec2(800., 1600.), screen);
        assert_eq!(landscape.size(), egui::vec2(0.5, 1.));
        assert_eq!(portrait.size(), egui::vec2(1., 0.5));
        assert_eq!(landscape.center(), egui::pos2(0.5, 0.5));
        assert_eq!(portrait.center(), landscape.center());
    }
}
