//! The launch intro: the Cortadis mark extruded into a solid and spun in 3D, in the
//! spirit of donut.c. Points are sampled on the solid's faces and walls, rotated on two
//! axes, projected with perspective into a z-buffer, and shaded by how much each surface
//! faces the light. Pixels are half-block cells (two per character, true colour), so the
//! mark reads clearly even in a small terminal. The spin eases out to face front, the
//! wordmark types in under it, everything fades, and the dashboard takes over.
//!
//! All the frame math is pure (`Model::shade`), so it is tested without a terminal.

use super::theme::Theme;
use ratatui::Frame;
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};

/// The mark from packages/web/static/favicon.svg: its three strokes, flattened to
/// polygons (cubic curves sampled) and normalised to [-1, 1] around their centre, y down.
#[allow(clippy::approx_constant)] // Coordinates, not π.
const MARK: &[&[(f32, f32)]] = &[
    &[
        (0.123, -0.461),
        (0.121, -0.438),
        (0.116, -0.416),
        (0.107, -0.396),
        (0.095, -0.377),
        (0.081, -0.360),
        (0.064, -0.346),
        (0.045, -0.334),
        (0.025, -0.326),
        (0.003, -0.320),
        (-0.020, -0.319),
        (-0.140, -0.309),
        (-0.254, -0.281),
        (-0.360, -0.236),
        (-0.457, -0.176),
        (-0.543, -0.102),
        (-0.617, -0.017),
        (-0.677, 0.080),
        (-0.722, 0.186),
        (-0.750, 0.299),
        (-0.760, 0.419),
        (-0.760, 0.512),
        (-0.761, 0.519),
        (-0.762, 0.525),
        (-0.764, 0.531),
        (-0.768, 0.536),
        (-0.772, 0.541),
        (-0.776, 0.545),
        (-0.782, 0.548),
        (-0.787, 0.550),
        (-0.794, 0.552),
        (-0.800, 0.552),
        (-0.960, 0.552),
        (-0.966, 0.552),
        (-0.973, 0.550),
        (-0.978, 0.548),
        (-0.984, 0.545),
        (-0.988, 0.541),
        (-0.992, 0.536),
        (-0.996, 0.531),
        (-0.998, 0.525),
        (-0.999, 0.519),
        (-1.000, 0.512),
        (-1.000, 0.419),
        (-0.989, 0.273),
        (-0.958, 0.134),
        (-0.907, 0.003),
        (-0.839, -0.117),
        (-0.755, -0.227),
        (-0.657, -0.323),
        (-0.546, -0.405),
        (-0.424, -0.471),
        (-0.293, -0.520),
        (-0.153, -0.550),
        (-0.147, -0.551),
        (-0.142, -0.553),
        (-0.136, -0.556),
        (-0.132, -0.559),
        (-0.128, -0.563),
        (-0.124, -0.568),
        (-0.121, -0.573),
        (-0.119, -0.578),
        (-0.118, -0.584),
        (-0.117, -0.590),
        (-0.117, -0.841),
        (-0.117, -0.848),
        (-0.115, -0.854),
        (-0.113, -0.860),
        (-0.109, -0.865),
        (-0.105, -0.870),
        (-0.101, -0.874),
        (-0.096, -0.877),
        (-0.090, -0.879),
        (-0.084, -0.881),
        (-0.077, -0.881),
        (0.083, -0.881),
        (0.089, -0.881),
        (0.096, -0.879),
        (0.101, -0.877),
        (0.106, -0.874),
        (0.111, -0.870),
        (0.115, -0.865),
        (0.118, -0.860),
        (0.121, -0.854),
        (0.122, -0.848),
        (0.123, -0.841),
        (0.123, -0.461),
    ],
    &[
        (0.760, -0.554),
        (0.760, -0.413),
        (0.751, -0.295),
        (0.723, -0.183),
        (0.679, -0.078),
        (0.620, 0.018),
        (0.548, 0.103),
        (0.464, 0.177),
        (0.369, 0.237),
        (0.265, 0.282),
        (0.153, 0.310),
        (0.035, 0.321),
        (0.026, 0.321),
        (0.002, 0.323),
        (-0.019, 0.329),
        (-0.040, 0.337),
        (-0.059, 0.349),
        (-0.075, 0.363),
        (-0.090, 0.380),
        (-0.101, 0.399),
        (-0.110, 0.419),
        (-0.115, 0.441),
        (-0.117, 0.464),
        (-0.117, 0.841),
        (-0.117, 0.848),
        (-0.115, 0.854),
        (-0.113, 0.860),
        (-0.109, 0.865),
        (-0.105, 0.870),
        (-0.101, 0.874),
        (-0.096, 0.877),
        (-0.090, 0.879),
        (-0.084, 0.881),
        (-0.077, 0.881),
        (0.083, 0.881),
        (0.089, 0.881),
        (0.096, 0.879),
        (0.101, 0.877),
        (0.106, 0.874),
        (0.111, 0.870),
        (0.115, 0.865),
        (0.118, 0.860),
        (0.121, 0.854),
        (0.122, 0.848),
        (0.123, 0.841),
        (0.123, 0.593),
        (0.123, 0.587),
        (0.125, 0.581),
        (0.127, 0.576),
        (0.130, 0.571),
        (0.133, 0.566),
        (0.137, 0.562),
        (0.142, 0.558),
        (0.147, 0.556),
        (0.153, 0.554),
        (0.159, 0.552),
        (0.298, 0.523),
        (0.429, 0.474),
        (0.550, 0.408),
        (0.660, 0.326),
        (0.758, 0.230),
        (0.841, 0.121),
        (0.908, 0.001),
        (0.958, -0.129),
        (0.989, -0.268),
        (1.000, -0.413),
        (1.000, -0.554),
        (0.999, -0.560),
        (0.998, -0.566),
        (0.996, -0.572),
        (0.992, -0.577),
        (0.988, -0.582),
        (0.984, -0.586),
        (0.978, -0.589),
        (0.973, -0.592),
        (0.966, -0.593),
        (0.960, -0.594),
        (0.800, -0.594),
        (0.794, -0.593),
        (0.787, -0.592),
        (0.782, -0.589),
        (0.776, -0.586),
        (0.772, -0.582),
        (0.768, -0.577),
        (0.764, -0.572),
        (0.762, -0.566),
        (0.761, -0.560),
        (0.760, -0.554),
    ],
    &[
        (-0.003, -0.121),
        (-0.094, -0.114),
        (-0.180, -0.093),
        (-0.260, -0.059),
        (-0.334, -0.013),
        (-0.399, 0.043),
        (-0.455, 0.108),
        (-0.500, 0.181),
        (-0.534, 0.262),
        (-0.556, 0.348),
        (-0.563, 0.439),
        (-0.563, 0.690),
        (-0.562, 0.696),
        (-0.561, 0.703),
        (-0.558, 0.708),
        (-0.555, 0.714),
        (-0.551, 0.718),
        (-0.546, 0.722),
        (-0.541, 0.726),
        (-0.536, 0.728),
        (-0.529, 0.729),
        (-0.523, 0.730),
        (-0.363, 0.730),
        (-0.356, 0.729),
        (-0.350, 0.728),
        (-0.344, 0.726),
        (-0.339, 0.722),
        (-0.335, 0.718),
        (-0.331, 0.714),
        (-0.327, 0.708),
        (-0.325, 0.703),
        (-0.323, 0.696),
        (-0.323, 0.690),
        (-0.323, 0.439),
        (-0.319, 0.387),
        (-0.307, 0.337),
        (-0.287, 0.292),
        (-0.261, 0.250),
        (-0.229, 0.212),
        (-0.192, 0.180),
        (-0.150, 0.154),
        (-0.104, 0.135),
        (-0.055, 0.123),
        (-0.003, 0.119),
        (0.088, 0.111),
        (0.174, 0.090),
        (0.254, 0.056),
        (0.328, 0.011),
        (0.393, -0.045),
        (0.449, -0.111),
        (0.495, -0.184),
        (0.529, -0.264),
        (0.550, -0.351),
        (0.557, -0.441),
        (0.557, -0.721),
        (0.557, -0.728),
        (0.555, -0.734),
        (0.553, -0.740),
        (0.549, -0.745),
        (0.545, -0.750),
        (0.541, -0.754),
        (0.536, -0.757),
        (0.530, -0.759),
        (0.524, -0.761),
        (0.517, -0.761),
        (0.357, -0.761),
        (0.351, -0.761),
        (0.344, -0.759),
        (0.339, -0.757),
        (0.334, -0.754),
        (0.329, -0.750),
        (0.325, -0.745),
        (0.322, -0.740),
        (0.319, -0.734),
        (0.318, -0.728),
        (0.317, -0.721),
        (0.317, -0.441),
        (0.313, -0.390),
        (0.301, -0.340),
        (0.281, -0.294),
        (0.255, -0.252),
        (0.223, -0.215),
        (0.186, -0.183),
        (0.144, -0.157),
        (0.098, -0.138),
        (0.049, -0.126),
        (-0.003, -0.121),
    ],
];

/// Seconds: the spin, the wordmark typing in, a short hold, and the fade.
pub const SPIN: f32 = 1.2;
const TYPE_END: f32 = 1.6;
const HOLD_END: f32 = 1.8;
pub const TOTAL: f32 = 2.1;
const WORDMARK: &str = "cortadis";
/// Half the extrusion depth, in mark units.
const DEPTH: f32 = 0.14;
/// Camera distance; larger is flatter perspective.
const CAMERA: f32 = 4.0;

/// The smallest terminal the intro draws in; smaller ones skip straight to the dashboard.
pub const MIN_COLS: u16 = 36;
pub const MIN_ROWS: u16 = 14;

/// Whether to play the intro: not when asked not to (`--no-intro`,
/// `CORTADIS_NO_ANIMATION=1`, `NO_COLOR`), and not when the terminal is too small.
pub fn should_play(
    no_intro: bool,
    env: impl Fn(&str) -> Option<String>,
    cols: u16,
    rows: u16,
) -> bool {
    let no_color = env("NO_COLOR").is_some_and(|v| !v.is_empty());
    let no_anim = env("CORTADIS_NO_ANIMATION").is_some_and(|v| v != "0" && !v.is_empty());
    !no_intro && !no_color && !no_anim && cols >= MIN_COLS && rows >= MIN_ROWS
}

fn inside(x: f32, y: f32) -> bool {
    // Even-odd over all three strokes; they don't overlap.
    let mut hit = false;
    for poly in MARK {
        let n = poly.len();
        for i in 0..n {
            let (x1, y1) = poly[i];
            let (x2, y2) = poly[(i + 1) % n];
            if (y1 > y) != (y2 > y) && x < x1 + (y - y1) * (x2 - x1) / (y2 - y1) {
                hit = !hit;
            }
        }
    }
    hit
}

#[derive(Clone, Copy, Debug)]
struct Point {
    p: [f32; 3],
    n: [f32; 3],
}

/// The sampled solid for one output size: rebuilt when the terminal is resized.
pub struct Model {
    pub px_w: usize,
    pub px_h: usize,
    /// Pixels per mark unit when facing front.
    radius: f32,
    cx: f32,
    cy: f32,
    points: Vec<Point>,
}

impl Model {
    /// A model for a `cols` x `rows` terminal (two pixels per row).
    pub fn new(cols: u16, rows: u16) -> Self {
        let px_w = cols as usize;
        let px_h = rows as usize * 2;
        let radius = (px_w.min(px_h) as f32 * 0.36).max(1.0);
        // A little above centre, leaving room for the wordmark.
        let (cx, cy) = (px_w as f32 / 2.0, px_h as f32 * 0.45);
        // Sample finer than a pixel so no holes open when the mark turns toward you.
        let step = 0.6 / radius;
        let mut points = Vec::new();
        let n = (2.0 / step) as i32;
        for j in 0..=n {
            for i in 0..=n {
                let (x, y) = (-1.0 + i as f32 * step, -1.0 + j as f32 * step);
                if inside(x, y) {
                    points.push(Point {
                        p: [x, y, -DEPTH],
                        n: [0.0, 0.0, -1.0],
                    });
                    points.push(Point {
                        p: [x, y, DEPTH],
                        n: [0.0, 0.0, 1.0],
                    });
                }
            }
        }
        let depth_steps = ((2.0 * DEPTH) / step).ceil().max(1.0) as usize;
        for poly in MARK {
            for k in 0..poly.len() {
                let (x1, y1) = poly[k];
                let (x2, y2) = poly[(k + 1) % poly.len()];
                let (dx, dy) = (x2 - x1, y2 - y1);
                let len = (dx * dx + dy * dy).sqrt();
                if len == 0.0 {
                    continue;
                }
                let mut nrm = [dy / len, -dx / len];
                let (mx, my) = ((x1 + x2) / 2.0, (y1 + y2) / 2.0);
                if inside(mx + nrm[0] * 0.01, my + nrm[1] * 0.01) {
                    nrm = [-nrm[0], -nrm[1]];
                }
                let along = (len / step).ceil() as usize;
                for a in 0..=along {
                    let f = a as f32 / along as f32;
                    for d in 0..=depth_steps {
                        let z = -DEPTH + 2.0 * DEPTH * d as f32 / depth_steps as f32;
                        points.push(Point {
                            p: [x1 + dx * f, y1 + dy * f, z],
                            n: [nrm[0], nrm[1], 0.0],
                        });
                    }
                }
            }
        }
        Self {
            px_w,
            px_h,
            radius,
            cx,
            cy,
            points,
        }
    }

    /// The rotation at time `t`: two turns around y and half a turn around x, easing out
    /// so the mark lands facing front at `SPIN`.
    pub fn angles(t: f32) -> (f32, f32) {
        let u = (t / SPIN).clamp(0.0, 1.0);
        let left = (1.0 - u).powi(3);
        (
            left * std::f32::consts::PI,
            left * std::f32::consts::TAU * 2.0,
        )
    }

    /// Luminance per pixel (row-major, `px_w * px_h`), in 0..=1, or a negative number
    /// where nothing is drawn.
    pub fn shade(&self, t: f32) -> Vec<f32> {
        let (a, b) = Self::angles(t);
        let (sa, ca, sb, cb) = (a.sin(), a.cos(), b.sin(), b.cos());
        let rotate = |v: [f32; 3]| {
            let (y, z) = (v[1] * ca - v[2] * sa, v[1] * sa + v[2] * ca);
            [v[0] * cb + z * sb, y, -v[0] * sb + z * cb]
        };
        // From the upper left, in front.
        let light = {
            let l = [-0.5f32, -0.7, -1.0];
            let m = (l[0] * l[0] + l[1] * l[1] + l[2] * l[2]).sqrt();
            [l[0] / m, l[1] / m, l[2] / m]
        };
        let mut lum = vec![-1.0f32; self.px_w * self.px_h];
        let mut zbuf = vec![0.0f32; self.px_w * self.px_h];
        for pt in &self.points {
            let p = rotate(pt.p);
            let ooz = 1.0 / (p[2] + CAMERA);
            let sx = self.cx + self.radius * CAMERA * p[0] * ooz;
            let sy = self.cy + self.radius * CAMERA * p[1] * ooz;
            if sx < 0.0 || sy < 0.0 {
                continue;
            }
            let (x, y) = (sx as usize, sy as usize);
            if x >= self.px_w || y >= self.px_h {
                continue;
            }
            let i = y * self.px_w + x;
            if ooz > zbuf[i] {
                zbuf[i] = ooz;
                let n = rotate(pt.n);
                let d = n[0] * light[0] + n[1] * light[1] + n[2] * light[2];
                lum[i] = 0.12 + 0.88 * d.max(0.0);
            }
        }
        lum
    }

    /// The cell row the wordmark sits on, under the mark.
    fn wordmark_row(&self) -> usize {
        ((self.cy + self.radius * 1.05) / 2.0) as usize + 1
    }
}

/// How much of the wordmark shows at `t`.
fn typed(t: f32) -> usize {
    if t < SPIN {
        return 0;
    }
    (((t - SPIN) / (TYPE_END - SPIN)) * WORDMARK.len() as f32)
        .ceil()
        .clamp(0.0, WORDMARK.len() as f32) as usize
}

/// 1 while showing, falling to 0 over the fade.
fn alpha(t: f32) -> f32 {
    if t <= HOLD_END {
        1.0
    } else {
        (1.0 - (t - HOLD_END) / (TOTAL - HOLD_END)).clamp(0.0, 1.0)
    }
}

fn rgb(c: Color) -> [f32; 3] {
    match c {
        Color::Rgb(r, g, b) => [r as f32, g as f32, b as f32],
        _ => [128.0; 3],
    }
}

fn mix(a: [f32; 3], b: [f32; 3], f: f32) -> [f32; 3] {
    [
        a[0] + (b[0] - a[0]) * f,
        a[1] + (b[1] - a[1]) * f,
        a[2] + (b[2] - a[2]) * f,
    ]
}

fn color(c: [f32; 3]) -> Color {
    Color::Rgb(c[0] as u8, c[1] as u8, c[2] as u8)
}

/// Shadow to accent to highlight: a luminance ramp in the theme's own colours.
fn ramp(t: &Theme, l: f32) -> [f32; 3] {
    let (lo, mid, hi) = (rgb(t.line), rgb(t.accent_strong), rgb(t.text));
    if l < 0.55 {
        mix(lo, mid, l / 0.55)
    } else {
        mix(mid, hi, (l - 0.55) / 0.45)
    }
}

/// Draws the frame at `t` into `area`, rebuilding `model` if the size changed.
pub fn draw(frame: &mut Frame, model: &mut Option<Model>, t: f32, theme: &Theme) {
    let area = frame.area();
    if model
        .as_ref()
        .is_none_or(|m| m.px_w != area.width as usize || m.px_h != area.height as usize * 2)
    {
        *model = Some(Model::new(area.width, area.height));
    }
    let Some(m) = model.as_ref() else { return };
    paint(frame.buffer_mut(), area, m, t, theme);
}

fn paint(buf: &mut Buffer, area: Rect, m: &Model, t: f32, theme: &Theme) {
    let lum = m.shade(t);
    let fade = alpha(t);
    let bg = rgb(theme.bg);
    let px = |l: f32| {
        if l < 0.0 {
            bg
        } else {
            mix(bg, ramp(theme, l), fade)
        }
    };
    for row in 0..area.height as usize {
        for col in 0..area.width as usize {
            let top = px(lum[(row * 2) * m.px_w + col]);
            let bottom = px(lum[(row * 2 + 1) * m.px_w + col]);
            let cell = &mut buf[(area.x + col as u16, area.y + row as u16)];
            cell.set_symbol("▀")
                .set_style(Style::new().fg(color(top)).bg(color(bottom)));
        }
    }
    let shown = typed(t);
    let row = m.wordmark_row();
    if shown > 0 && row < area.height as usize {
        let x0 = (area.width as usize).saturating_sub(WORDMARK.len() * 2) / 2;
        let text = color(mix(bg, rgb(theme.text), fade));
        for (i, ch) in WORDMARK.chars().take(shown).enumerate() {
            let x = x0 + i * 2;
            if x < area.width as usize {
                let cell = &mut buf[(area.x + x as u16, area.y + row as u16)];
                cell.set_symbol(&ch.to_string())
                    .set_style(Style::new().fg(text).bg(theme.bg));
            }
        }
        // The rest of the wordmark row is plain background, not half-blocks.
        for x in 0..area.width as usize {
            let cell = &mut buf[(area.x + x as u16, area.y + row as u16)];
            if cell.symbol() == "▀" {
                cell.set_symbol(" ").set_style(Style::new().bg(theme.bg));
            }
        }
    }
}

/// The frame at `t` as plain text, with donut.c's luminance ramp: for reviewing the
/// intro without a terminal.
#[cfg(test)]
pub fn ascii(cols: u16, rows: u16, t: f32) -> Vec<String> {
    const RAMP: &[u8] = b".,-~:;=!*#$@";
    let m = Model::new(cols, rows);
    let lum = m.shade(t);
    let fade = alpha(t);
    let mut out: Vec<String> = (0..rows as usize)
        .map(|row| {
            (0..cols as usize)
                .map(|col| {
                    let a = lum[(row * 2) * m.px_w + col];
                    let b = lum[(row * 2 + 1) * m.px_w + col];
                    let l = a.max(b);
                    if l < 0.0 || fade == 0.0 {
                        ' '
                    } else {
                        RAMP[((l * fade) * (RAMP.len() - 1) as f32).round() as usize] as char
                    }
                })
                .collect()
        })
        .collect();
    let shown = typed(t);
    let row = m.wordmark_row();
    if shown > 0 && row < out.len() && fade > 0.0 {
        let x0 = (cols as usize).saturating_sub(WORDMARK.len() * 2) / 2;
        let mut line: Vec<char> = vec![' '; cols as usize];
        for (i, ch) in WORDMARK.chars().take(shown).enumerate() {
            if let Some(c) = line.get_mut(x0 + i * 2) {
                *c = ch;
            }
        }
        out[row] = line.into_iter().collect();
    }
    out.into_iter().map(|l| l.trim_end().to_owned()).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_projection_is_deterministic() {
        let m = Model::new(80, 24);
        assert_eq!(m.shade(0.4), m.shade(0.4));
        assert_eq!(ascii(80, 24, 0.7), ascii(80, 24, 0.7));
    }

    #[test]
    fn frames_render_at_tiny_and_huge_sizes() {
        for (w, h) in [(20, 10), (300, 100), (1, 1)] {
            let m = Model::new(w, h);
            for t in [0.0, 0.5, SPIN, TOTAL] {
                let lum = m.shade(t);
                assert_eq!(lum.len(), w as usize * h as usize * 2);
                assert!(lum.iter().all(|l| *l <= 1.0));
            }
            let mut terminal =
                ratatui::Terminal::new(ratatui::backend::TestBackend::new(w, h)).unwrap();
            let mut model = None;
            terminal
                .draw(|f| draw(f, &mut model, 1.5, &Theme::DARK))
                .unwrap();
        }
    }

    #[test]
    fn the_mark_lands_facing_front_and_fades_out() {
        assert_eq!(Model::angles(SPIN), (0.0, 0.0));
        let (a, b) = Model::angles(0.0);
        assert!(a > 3.0 && b > 12.0, "starts mid-spin");
        let m = Model::new(80, 24);
        let lit = m.shade(SPIN).iter().filter(|l| **l >= 0.0).count();
        assert!(lit > 200, "the mark is drawn: {lit} pixels");
        // Facing front, most of what shows is the evenly lit face (the rest is the walls
        // perspective lets you see).
        let face: Vec<f32> = m.shade(SPIN).into_iter().filter(|l| *l >= 0.0).collect();
        let front = 0.12 + 0.88 * (1.0 / (0.25f32 + 0.49 + 1.0).sqrt());
        assert!(face.iter().filter(|l| (**l - front).abs() < 1e-3).count() * 2 > face.len());
        assert!(
            ascii(80, 24, TOTAL).iter().all(|l| l.trim().is_empty()),
            "faded out at the end"
        );
        assert!(
            ascii(80, 24, HOLD_END)
                .iter()
                .any(|l| l.contains("c o r t a d i s"))
        );
    }

    #[test]
    fn skips_when_asked_or_too_small() {
        let none = |_: &str| None;
        assert!(should_play(false, none, 120, 36));
        assert!(!should_play(true, none, 120, 36));
        assert!(!should_play(
            false,
            |k: &str| (k == "NO_COLOR").then(|| "1".into()),
            120,
            36
        ));
        assert!(should_play(
            false,
            |k: &str| (k == "NO_COLOR").then(String::new),
            120,
            36
        ));
        assert!(!should_play(
            false,
            |k: &str| (k == "CORTADIS_NO_ANIMATION").then(|| "1".into()),
            120,
            36
        ));
        assert!(!should_play(false, none, 30, 36));
        assert!(!should_play(false, none, 120, 10));
    }
}
