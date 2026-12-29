//! Native Direct2D overlay. Coordinates are physical desktop pixels.
use fastshot_capture_core::{Frame, Rect};
use windows::Win32::{
    Foundation::HWND,
    Graphics::{
        Direct2D::{Common::*, *},
        Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
    },
};

pub struct Visual {
    pub bounds: Rect,
    pub selection: Option<Rect>,
    pub cursor: (i32, i32),
    pub path: Vec<(i32, i32)>,
}

pub struct Renderer {
    target: ID2D1HwndRenderTarget,
    bitmap: Option<ID2D1Bitmap>,
    dim: ID2D1SolidColorBrush,
    border: ID2D1SolidColorBrush,
}

fn rect(l: f32, t: f32, r: f32, b: f32) -> D2D_RECT_F {
    D2D_RECT_F {
        left: l,
        top: t,
        right: r,
        bottom: b,
    }
}
fn color(r: f32, g: f32, b: f32, a: f32) -> D2D1_COLOR_F {
    D2D1_COLOR_F { r, g, b, a }
}

impl Renderer {
    pub fn new(hwnd: HWND, width: u32, height: u32) -> windows::core::Result<Self> {
        unsafe {
            let factory: ID2D1Factory = D2D1CreateFactory(D2D1_FACTORY_TYPE_SINGLE_THREADED, None)?;
            let props = D2D1_RENDER_TARGET_PROPERTIES {
                dpiX: 96.0,
                dpiY: 96.0,
                ..Default::default()
            };
            let hwnd_props = D2D1_HWND_RENDER_TARGET_PROPERTIES {
                hwnd,
                pixelSize: D2D_SIZE_U { width, height },
                ..Default::default()
            };
            let target = factory.CreateHwndRenderTarget(&props, &hwnd_props)?;
            let dim = target.CreateSolidColorBrush(&color(0.0, 0.0, 0.0, 0.42), None)?;
            let border = target.CreateSolidColorBrush(&color(0.1, 0.8, 1.0, 1.0), None)?;
            Ok(Self {
                target,
                bitmap: None,
                dim,
                border,
            })
        }
    }
    pub fn freeze(&mut self, frame: &Frame) -> windows::core::Result<()> {
        let mut bgra = frame.rgba.to_vec();
        for p in bgra.chunks_exact_mut(4) {
            p.swap(0, 2);
            p[3] = 255;
        }
        let props = D2D1_BITMAP_PROPERTIES {
            pixelFormat: D2D1_PIXEL_FORMAT {
                format: DXGI_FORMAT_B8G8R8A8_UNORM,
                alphaMode: D2D1_ALPHA_MODE_IGNORE,
            },
            dpiX: 96.0,
            dpiY: 96.0,
        };
        self.bitmap = Some(unsafe {
            self.target.CreateBitmap(
                D2D_SIZE_U {
                    width: frame.rect.width,
                    height: frame.rect.height,
                },
                Some(bgra.as_ptr().cast()),
                frame.rect.width * 4,
                &props,
            )?
        });
        Ok(())
    }
    pub fn paint(&self, v: Option<&Visual>) -> windows::core::Result<()> {
        let Some(v) = v else { return Ok(()) };
        let Some(bitmap) = self.bitmap.as_ref() else {
            return Ok(());
        };
        unsafe {
            self.target.BeginDraw();
            self.target.DrawBitmap(
                bitmap,
                None,
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                None,
            );
            let w = v.bounds.width as f32;
            let h = v.bounds.height as f32;
            if let Some(s) = v.selection {
                let l = (s.x - v.bounds.x) as f32;
                let t = (s.y - v.bounds.y) as f32;
                let r = l + s.width as f32;
                let b = t + s.height as f32;
                for area in [
                    rect(0.0, 0.0, w, t),
                    rect(0.0, b, w, h),
                    rect(0.0, t, l, b),
                    rect(r, t, w, b),
                ] {
                    self.target.FillRectangle(&area, &self.dim);
                }
                self.target
                    .DrawRectangle(&rect(l, t, r, b), &self.border, 2.0, None);
                self.digits(s.width, l + 4.0, (t - 15.0).max(1.0));
                self.digits(s.height, l + 4.0, (t - 29.0).max(1.0));
            } else {
                self.target.FillRectangle(&rect(0.0, 0.0, w, h), &self.dim);
            }
            for &(x, y) in &v.path {
                let x = (x - v.bounds.x) as f32;
                let y = (y - v.bounds.y) as f32;
                self.target
                    .FillRectangle(&rect(x, y, x + 3.0, y + 3.0), &self.border);
            }
            let x = (v.cursor.0 - v.bounds.x) as f32;
            let y = (v.cursor.1 - v.bounds.y) as f32;
            let sw = 17.0_f32.min(w);
            let sh = 17.0_f32.min(h);
            let sx = (x - sw / 2.0).clamp(0.0, (w - sw).max(0.0));
            let sy = (y - sh / 2.0).clamp(0.0, (h - sh).max(0.0));
            let mx = if x + 150.0 < w {
                x + 18.0
            } else {
                (x - 146.0).max(0.0)
            };
            let my = if y + 150.0 < h {
                y + 18.0
            } else {
                (y - 146.0).max(0.0)
            };
            let dest = rect(mx, my, mx + 128.0, my + 128.0);
            self.target.DrawBitmap(
                bitmap,
                Some(&dest),
                1.0,
                D2D1_BITMAP_INTERPOLATION_MODE_NEAREST_NEIGHBOR,
                Some(&rect(sx, sy, sx + sw, sy + sh)),
            );
            self.target.DrawRectangle(&dest, &self.border, 2.0, None);
            self.target.EndDraw(None, None)
        }
    }
    // Seven-segment pixel dimensions remain legible at any DPI.
    unsafe fn digits(&self, n: u32, x: f32, y: f32) {
        const SEG: [u8; 10] = [0x3f, 0x06, 0x5b, 0x4f, 0x66, 0x6d, 0x7d, 0x07, 0x7f, 0x6f];
        let segments = [
            (2., 0., 8., 2.),
            (8., 2., 10., 6.),
            (8., 8., 10., 12.),
            (2., 12., 8., 14.),
            (0., 8., 2., 12.),
            (0., 2., 2., 6.),
            (2., 6., 8., 8.),
        ];
        for (i, c) in n.to_string().bytes().enumerate() {
            let ox = x + i as f32 * 12.0;
            for (bit, (l, t, r, b)) in segments.iter().enumerate() {
                if SEG[(c - b'0') as usize] & (1 << bit) != 0 {
                    unsafe {
                        self.target
                            .FillRectangle(&rect(ox + l, y + t, ox + r, y + b), &self.border);
                    }
                }
            }
        }
    }
}
