//! Image editor and preview. All edits are applied to the exported raster.
use eframe::egui::{self, Color32, Pos2, Rect, Sense, Stroke, StrokeKind};
use image::{Rgba, RgbaImage};
use std::{collections::VecDeque, path::PathBuf};

fn save_dialog(current: &str) -> anyhow::Result<Option<String>> {
    use windows::{
        core::{w, PWSTR},
        Win32::UI::Controls::Dialogs::{
            CommDlgExtendedError, GetSaveFileNameW, OFN_EXPLORER, OFN_NOCHANGEDIR,
            OFN_OVERWRITEPROMPT, OFN_PATHMUSTEXIST, OPENFILENAMEW,
        },
    };
    let initial: Vec<u16> = current.encode_utf16().collect();
    let mut file = vec![0u16; 32768];
    anyhow::ensure!(initial.len() < file.len(), "File path is too long");
    file[..initial.len()].copy_from_slice(&initial);
    let mut dialog = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        lpstrFilter: w!("PNG image\0*.png\0JPEG image\0*.jpg;*.jpeg\0\0"),
        nFilterIndex: 1,
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: file.len() as u32,
        lpstrTitle: w!("Save FastShot image"),
        lpstrDefExt: w!("png"),
        Flags: OFN_EXPLORER | OFN_NOCHANGEDIR | OFN_OVERWRITEPROMPT | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    unsafe {
        if GetSaveFileNameW(&mut dialog).as_bool() {
            let end = file.iter().position(|&c| c == 0).unwrap_or(file.len());
            Ok(Some(String::from_utf16(&file[..end])?))
        } else {
            let error = CommDlgExtendedError().0;
            anyhow::ensure!(error == 0, "Save dialog failed with code {error}");
            Ok(None)
        }
    }
}

#[derive(Clone, Copy, PartialEq)]
enum Tool {
    Pen,
    Line,
    Arrow,
    Rectangle,
    Ellipse,
    Crop,
    Redact,
    Text,
}

pub struct Editor {
    image: RgbaImage,
    texture: Option<egui::TextureHandle>,
    dirty: bool,
    undo: VecDeque<RgbaImage>,
    redo: Vec<RgbaImage>,
    tool: Tool,
    start: Option<(u32, u32)>,
    points: Vec<(u32, u32)>,
    color: [u8; 4],
    thickness: f32,
    text: String,
    path: String,
    status: String,
    resize_w: u32,
    resize_h: u32,
}

impl Editor {
    pub fn load(path: PathBuf) -> anyhow::Result<Self> {
        let image = image::open(&path)?.to_rgba8();
        Self::from_image(image)
    }
    pub fn from_image(image: RgbaImage) -> anyhow::Result<Self> {
        let (resize_w, resize_h) = image.dimensions();
        let output = std::env::current_dir()?
            .join("FastShot.png")
            .display()
            .to_string();
        Ok(Self {
            image,
            texture: None,
            dirty: true,
            undo: VecDeque::new(),
            redo: Vec::new(),
            tool: Tool::Pen,
            start: None,
            points: Vec::new(),
            color: [255, 40, 40, 255],
            thickness: 3.0,
            text: String::new(),
            path: output,
            status: String::new(),
            resize_w,
            resize_h,
        })
    }
    fn checkpoint(&mut self) {
        if self.undo.len() >= 12 {
            self.undo.pop_front();
        }
        self.undo.push_back(self.image.clone());
        self.redo.clear();
    }
    fn undo(&mut self) {
        if let Some(old) = self.undo.pop_back() {
            self.redo.push(std::mem::replace(&mut self.image, old));
            self.dirty = true;
        }
    }
    fn redo(&mut self) {
        if let Some(next) = self.redo.pop() {
            self.undo
                .push_back(std::mem::replace(&mut self.image, next));
            self.dirty = true;
        }
    }
    fn commit(&mut self, a: (u32, u32), b: (u32, u32)) {
        if self.tool == Tool::Text {
            return;
        }
        self.checkpoint();
        let color = Rgba(self.color);
        let radius = (self.thickness / 2.0).max(1.0) as i32;
        match self.tool {
            Tool::Pen => {
                let mut last = a;
                for &p in &self.points {
                    line(&mut self.image, last, p, color, radius);
                    last = p;
                }
                line(&mut self.image, last, b, color, radius);
            }
            Tool::Line => line(&mut self.image, a, b, color, radius),
            Tool::Arrow => {
                line(&mut self.image, a, b, color, radius);
                let angle = (b.1 as f64 - a.1 as f64).atan2(b.0 as f64 - a.0 as f64);
                let len = (self.thickness as f64 * 5.0).max(12.0);
                for offset in [-0.55, 0.55] {
                    let p = (
                        (b.0 as f64 - len * (angle + offset).cos()).max(0.0) as u32,
                        (b.1 as f64 - len * (angle + offset).sin()).max(0.0) as u32,
                    );
                    line(&mut self.image, b, p, color, radius);
                }
            }
            Tool::Rectangle => {
                let c = (a.0, b.1);
                let d = (b.0, a.1);
                for (p, q) in [(a, c), (c, b), (b, d), (d, a)] {
                    line(&mut self.image, p, q, color, radius);
                }
            }
            Tool::Ellipse => {
                let (cx, cy) = (
                    (a.0 as f64 + b.0 as f64) / 2.0,
                    (a.1 as f64 + b.1 as f64) / 2.0,
                );
                let (rx, ry) = (
                    ((a.0 as f64 - b.0 as f64).abs() / 2.0).max(1.0),
                    ((a.1 as f64 - b.1 as f64).abs() / 2.0).max(1.0),
                );
                let mut last = (a.0, a.1);
                for i in 0..=360 {
                    let t = (i as f64).to_radians();
                    let p = (
                        (cx + rx * t.cos()).max(0.0) as u32,
                        (cy + ry * t.sin()).max(0.0) as u32,
                    );
                    if i > 0 {
                        line(&mut self.image, last, p, color, radius);
                    }
                    last = p;
                }
            }
            Tool::Crop | Tool::Redact => {
                let x = a.0.min(b.0);
                let y = a.1.min(b.1);
                let w =
                    a.0.max(b.0)
                        .saturating_sub(x)
                        .max(1)
                        .min(self.image.width() - x);
                let h =
                    a.1.max(b.1)
                        .saturating_sub(y)
                        .max(1)
                        .min(self.image.height() - y);
                if self.tool == Tool::Crop {
                    self.image = image::imageops::crop_imm(&self.image, x, y, w, h).to_image();
                } else {
                    // Opaque fill permanently replaces the underlying pixels.
                    for yy in y..y + h {
                        for xx in x..x + w {
                            self.image.put_pixel(xx, yy, Rgba([0, 0, 0, 255]));
                        }
                    }
                }
            }
            Tool::Text => {}
        }
        self.dirty = true;
    }

    fn place_text(&mut self, origin: (u32, u32)) {
        if self.text.is_empty() {
            return;
        }
        use cosmic_text::{Attrs, Buffer, Color, FontSystem, Metrics, Shaping, SwashCache};
        let mut fonts = FontSystem::new();
        let mut cache = SwashCache::new();
        let mut buffer = Buffer::new(&mut fonts, Metrics::new(28.0, 35.0));
        buffer.set_size(
            &mut fonts,
            Some((self.image.width() - origin.0) as f32),
            Some((self.image.height() - origin.1) as f32),
        );
        buffer.set_text(&mut fonts, &self.text, Attrs::new(), Shaping::Advanced);
        buffer.shape_until_scroll(&mut fonts, false);
        self.checkpoint();
        let color = Color::rgba(self.color[0], self.color[1], self.color[2], self.color[3]);
        let image = &mut self.image;
        buffer.draw(&mut fonts, &mut cache, color, |x, y, w, h, c| {
            let (r, g, b, a) = c.as_rgba_tuple();
            for dy in 0..h {
                for dx in 0..w {
                    let px = i64::from(origin.0) + i64::from(x) + i64::from(dx);
                    let py = i64::from(origin.1) + i64::from(y) + i64::from(dy);
                    if px >= 0
                        && py >= 0
                        && px < i64::from(image.width())
                        && py < i64::from(image.height())
                    {
                        let p = image.get_pixel_mut(px as u32, py as u32);
                        for (channel, source) in p.0[..3].iter_mut().zip([r, g, b]) {
                            *channel = ((u32::from(source) * u32::from(a)
                                + u32::from(*channel) * (255 - u32::from(a))
                                + 127)
                                / 255) as u8;
                        }
                        p.0[3] = p.0[3].max(a);
                    }
                }
            }
        });
        self.dirty = true;
    }
}

fn dot(img: &mut RgbaImage, x: i32, y: i32, color: Rgba<u8>, r: i32) {
    for yy in -r..=r {
        for xx in -r..=r {
            let (px, py) = (x + xx, y + yy);
            if xx * xx + yy * yy <= r * r
                && px >= 0
                && py >= 0
                && (px as u32) < img.width()
                && (py as u32) < img.height()
            {
                img.put_pixel(px as u32, py as u32, color);
            }
        }
    }
}
fn line(img: &mut RgbaImage, a: (u32, u32), b: (u32, u32), color: Rgba<u8>, r: i32) {
    let (mut x, mut y) = (a.0 as i32, a.1 as i32);
    let (x1, y1) = (b.0 as i32, b.1 as i32);
    let dx = (x1 - x).abs();
    let sx = if x < x1 { 1 } else { -1 };
    let dy = -(y1 - y).abs();
    let sy = if y < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        dot(img, x, y, color, r);
        if x == x1 && y == y1 {
            break;
        }
        let e = 2 * err;
        if e >= dy {
            err += dy;
            x += sx;
        }
        if e <= dx {
            err += dx;
            y += sy;
        }
    }
}

impl eframe::App for Editor {
    fn update(&mut self, ctx: &egui::Context, _: &mut eframe::Frame) {
        if self.dirty {
            let size = [self.image.width() as usize, self.image.height() as usize];
            let data = egui::ColorImage::from_rgba_unmultiplied(size, self.image.as_raw());
            if let Some(t) = self.texture.as_mut() {
                t.set(data, egui::TextureOptions::LINEAR);
            } else {
                self.texture =
                    Some(ctx.load_texture("capture", data, egui::TextureOptions::LINEAR));
            }
            self.dirty = false;
        }
        egui::TopBottomPanel::top("tools").show(ctx, |ui| {
            ui.horizontal_wrapped(|ui| {
                for (tool, label) in [
                    (Tool::Pen, "Pen"),
                    (Tool::Line, "Line"),
                    (Tool::Arrow, "Arrow"),
                    (Tool::Rectangle, "Rectangle"),
                    (Tool::Ellipse, "Ellipse"),
                    (Tool::Crop, "Crop"),
                    (Tool::Redact, "Redact"),
                    (Tool::Text, "Text"),
                ] {
                    ui.selectable_value(&mut self.tool, tool, label);
                }
                ui.color_edit_button_srgba_unmultiplied(&mut self.color);
                ui.add(egui::Slider::new(&mut self.thickness, 1.0..=20.0).text("Width"));
                if ui.button("Undo").clicked() {
                    self.undo();
                }
                if ui.button("Redo").clicked() {
                    self.redo();
                }
                if ui.button("Rotate").clicked() {
                    self.checkpoint();
                    self.image = image::imageops::rotate90(&self.image);
                    self.dirty = true;
                }
                if ui.button("Copy").clicked() {
                    self.status = match arboard::Clipboard::new().and_then(|mut c| {
                        c.set_image(arboard::ImageData {
                            width: self.image.width() as usize,
                            height: self.image.height() as usize,
                            bytes: std::borrow::Cow::Borrowed(self.image.as_raw()),
                        })
                    }) {
                        Ok(()) => "Copied".into(),
                        Err(e) => e.to_string(),
                    };
                }
            });
            if self.tool == Tool::Text {
                ui.horizontal(|ui| {
                    ui.label("Text to place");
                    ui.text_edit_singleline(&mut self.text);
                });
            }
            ui.horizontal(|ui| {
                ui.text_edit_singleline(&mut self.path);
                let mut save = ui.button("Save").clicked();
                if ui.button("Save As").clicked() {
                    match save_dialog(&self.path) {
                        Ok(Some(path)) => {
                            self.path = path;
                            save = true;
                        }
                        Ok(None) => {}
                        Err(e) => self.status = e.to_string(),
                    }
                }
                if save {
                    self.status = match self.image.save(&self.path) {
                        Ok(()) => "Saved".into(),
                        Err(e) => e.to_string(),
                    };
                }
                ui.add(
                    egui::DragValue::new(&mut self.resize_w)
                        .range(1..=16384)
                        .prefix("W "),
                );
                ui.add(
                    egui::DragValue::new(&mut self.resize_h)
                        .range(1..=16384)
                        .prefix("H "),
                );
                if ui.button("Resize").clicked()
                    && u64::from(self.resize_w) * u64::from(self.resize_h) <= 64_000_000
                {
                    self.checkpoint();
                    self.image = image::imageops::resize(
                        &self.image,
                        self.resize_w,
                        self.resize_h,
                        image::imageops::FilterType::Lanczos3,
                    );
                    self.dirty = true;
                }
            });
            ui.label(&self.status);
        });
        egui::CentralPanel::default().show(ctx, |ui| {
            let Some(texture) = self.texture.as_ref() else {
                return;
            };
            let avail = ui.available_size();
            let iw = self.image.width() as f32;
            let ih = self.image.height() as f32;
            let scale = (avail.x / iw).min(avail.y / ih).min(1.0).max(0.001);
            let (rect, response) =
                ui.allocate_exact_size(egui::vec2(iw * scale, ih * scale), Sense::click_and_drag());
            ui.painter().image(
                texture.id(),
                rect,
                Rect::from_min_max(Pos2::ZERO, egui::pos2(1.0, 1.0)),
                Color32::WHITE,
            );
            let point = |p: Pos2| {
                (
                    ((p.x - rect.min.x) / scale).clamp(0.0, iw - 1.0) as u32,
                    ((p.y - rect.min.y) / scale).clamp(0.0, ih - 1.0) as u32,
                )
            };
            if self.tool == Tool::Text && response.clicked() {
                if let Some(p) = response.interact_pointer_pos() {
                    self.place_text(point(p));
                }
            }
            if response.drag_started() {
                if let Some(p) = response.interact_pointer_pos() {
                    self.start = Some(point(p));
                    self.points.clear();
                }
            }
            if response.dragged() {
                if let Some(p) = response.interact_pointer_pos() {
                    self.points.push(point(p));
                    if let Some((x, y)) = self.start {
                        let a = egui::pos2(
                            rect.min.x + x as f32 * scale,
                            rect.min.y + y as f32 * scale,
                        );
                        ui.painter().rect_stroke(
                            Rect::from_two_pos(a, p),
                            0.0,
                            Stroke::new(1.0, Color32::YELLOW),
                            StrokeKind::Inside,
                        );
                    }
                }
            }
            if response.drag_stopped() {
                if let (Some(a), Some(p)) = (self.start.take(), response.interact_pointer_pos()) {
                    self.commit(a, point(p));
                }
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn mixed_script_annotation_renders_pixels() {
        let image = RgbaImage::from_pixel(600, 100, Rgba([255, 255, 255, 255]));
        let mut editor = Editor::from_image(image.clone()).unwrap();
        editor.text = "مرحبا FastShot 123".into();
        editor.place_text((5, 5));
        assert_ne!(editor.image, image);
        editor.undo();
        assert_eq!(editor.image, image);
    }
}
