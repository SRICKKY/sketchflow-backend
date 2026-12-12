//! Hand-drawn outlines for rectangles, ellipses and diamonds: a port of the
//! editor's `geometry/roughOutline.ts`, so `render_board` wobbles a shape
//! the same way the canvas does. Keep the two in step.
//!
//! The true outline is sampled densely (rounded corners included), then each
//! point is nudged by smooth, periodic noise: a sum of a few sine waves with
//! a whole number of cycles around the shape, so the wobble follows the
//! outline and closes without a seam. Each shape is drawn twice with
//! different noise, like a marker going round twice.

use std::f64::consts::{FRAC_PI_2, PI, TAU};
use std::fmt::Write as _;

pub(super) type Point = (f64, f64);

/// Cycles of each noise wave around the outline, and its weight.
const HARMONICS: [f64; 3] = [2.0, 3.0, 5.0];
const WEIGHTS: [f64; 3] = [1.0, 0.6, 0.35];
const WEIGHT_SUM: f64 = 1.95;
/// Pen passes: the first is filled and stroked, the rest only stroked.
pub(super) const PASSES: usize = 2;
/// Spacing of outline samples, and the most samples a shape gets.
const STEP: f64 = 4.0;
const MAX_SAMPLES: f64 = 600.0;

/// The editor's `createRng`: a seeded Park-Miller generator.
pub(super) struct Rng(f64);

impl Rng {
    pub(super) fn new(seed: f64) -> Self {
        let mut s = seed.trunc() % 2_147_483_647.0;
        if s <= 0.0 {
            s += 2_147_483_646.0;
        }
        Self(s)
    }

    pub(super) fn next(&mut self) -> f64 {
        self.0 = (self.0 * 16_807.0) % 2_147_483_647.0;
        (self.0 - 1.0) / 2_147_483_646.0
    }
}

/// How far the outline may wander, in pixels.
pub(super) fn amplitude(roughness: f64, width: f64, height: f64) -> f64 {
    if roughness <= 0.0 {
        return 0.0;
    }
    let small = width.abs().min(height.abs());
    (roughness * 2.0).min((small * 0.06).max(0.5))
}

fn step(perimeter: f64) -> f64 {
    STEP.max(perimeter / MAX_SAMPLES)
}

fn sample_line(a: Point, b: Point, spacing: f64, out: &mut Vec<Point>) {
    let length = (b.0 - a.0).hypot(b.1 - a.1);
    let count = ((length / spacing).ceil() as usize).max(1);
    for i in 0..count {
        let t = i as f64 / count as f64;
        out.push((a.0 + (b.0 - a.0) * t, a.1 + (b.1 - a.1) * t));
    }
}

fn sample_arc(centre: Point, radius: f64, from: f64, to: f64, spacing: f64, out: &mut Vec<Point>) {
    let length = (to - from).abs() * radius;
    let count = ((length / spacing).ceil() as usize).max(2);
    for i in 0..count {
        let angle = from + (to - from) * i as f64 / count as f64;
        out.push((
            centre.0 + angle.cos() * radius,
            centre.1 + angle.sin() * radius,
        ));
    }
}

/// The outline of a rectangle with rounded corners, clockwise.
pub(super) fn rounded_rect(x: f64, y: f64, width: f64, height: f64, radius: f64) -> Vec<Point> {
    let (w, h) = (width.abs(), height.abs());
    let (left, top) = (x.min(x + width), y.min(y + height));
    let r = radius.min(w / 2.0).min(h / 2.0).max(0.0);
    let spacing = step(2.0 * (w + h));
    let (right, bottom) = (left + w, top + h);
    let mut out = Vec::new();
    sample_line((left + r, top), (right - r, top), spacing, &mut out);
    if r > 0.0 {
        sample_arc((right - r, top + r), r, -FRAC_PI_2, 0.0, spacing, &mut out);
    }
    sample_line((right, top + r), (right, bottom - r), spacing, &mut out);
    if r > 0.0 {
        sample_arc(
            (right - r, bottom - r),
            r,
            0.0,
            FRAC_PI_2,
            spacing,
            &mut out,
        );
    }
    sample_line((right - r, bottom), (left + r, bottom), spacing, &mut out);
    if r > 0.0 {
        sample_arc((left + r, bottom - r), r, FRAC_PI_2, PI, spacing, &mut out);
    }
    sample_line((left, bottom - r), (left, top + r), spacing, &mut out);
    if r > 0.0 {
        sample_arc(
            (left + r, top + r),
            r,
            PI,
            PI + FRAC_PI_2,
            spacing,
            &mut out,
        );
    }
    out
}

/// The outline of an ellipse, clockwise from its rightmost point.
pub(super) fn ellipse(cx: f64, cy: f64, rx: f64, ry: f64) -> Vec<Point> {
    let (a, b) = (rx.abs(), ry.abs());
    // Ramanujan's approximation of the perimeter.
    let perimeter = PI * (3.0 * (a + b) - ((3.0 * a + b) * (a + 3.0 * b)).sqrt());
    let count = (perimeter / STEP).ceil().clamp(24.0, MAX_SAMPLES) as usize;
    (0..count)
        .map(|i| {
            let angle = i as f64 / count as f64 * TAU;
            (cx + angle.cos() * a, cy + angle.sin() * b)
        })
        .collect()
}

/// The outline of a closed polygon through `corners`.
pub(super) fn polygon(corners: &[Point]) -> Vec<Point> {
    let n = corners.len();
    let perimeter: f64 = (0..n)
        .map(|i| {
            let (a, b) = (corners[i], corners[(i + 1) % n]);
            (b.0 - a.0).hypot(b.1 - a.1)
        })
        .sum();
    let spacing = step(perimeter);
    let mut out = Vec::new();
    for i in 0..n {
        sample_line(corners[i], corners[(i + 1) % n], spacing, &mut out);
    }
    out
}

/// The pen passes of a closed outline, each nudged by its own smooth noise.
/// With no amplitude there is one pass, the outline itself.
pub(super) fn roughen(outline: &[Point], seed: f64, amplitude: f64) -> Vec<Vec<Point>> {
    if amplitude <= 0.0 || outline.len() < 3 {
        return vec![outline.to_vec()];
    }
    // Where each point sits along the outline, from 0 to 1.
    let mut along = vec![0.0];
    for i in 1..outline.len() {
        let (a, b) = (outline[i - 1], outline[i]);
        along.push(along[i - 1] + (b.0 - a.0).hypot(b.1 - a.1));
    }
    let (first, last) = (outline[0], outline[outline.len() - 1]);
    let total = along[along.len() - 1] + (first.0 - last.0).hypot(first.1 - last.1);
    let mut rng = Rng::new(seed);
    (0..PASSES)
        .map(|_| {
            let phase_x: Vec<f64> = HARMONICS.iter().map(|_| rng.next() * TAU).collect();
            let phase_y: Vec<f64> = HARMONICS.iter().map(|_| rng.next() * TAU).collect();
            outline
                .iter()
                .zip(&along)
                .map(|(&(x, y), &distance)| {
                    let u = if total > 0.0 { distance / total } else { 0.0 };
                    let (mut dx, mut dy) = (0.0, 0.0);
                    for k in 0..HARMONICS.len() {
                        let turn = TAU * HARMONICS[k] * u;
                        dx += WEIGHTS[k] * (turn + phase_x[k]).sin();
                        dy += WEIGHTS[k] * (turn + phase_y[k]).sin();
                    }
                    (
                        x + amplitude * dx / WEIGHT_SUM,
                        y + amplitude * dy / WEIGHT_SUM,
                    )
                })
                .collect()
        })
        .collect()
}

/// SVG path data for a closed outline.
pub(super) fn path_data(points: &[Point]) -> String {
    let mut d = String::new();
    for (i, (x, y)) in points.iter().enumerate() {
        let (x, y) = ((x * 100.0).round() / 100.0, (y * 100.0).round() / 100.0);
        let _ = write!(d, "{}{x} {y} ", if i == 0 { "M" } else { "L" });
    }
    d.push('Z');
    d
}

#[cfg(test)]
mod tests {
    use super::*;

    fn drift(a: &[Point], b: &[Point]) -> f64 {
        a.iter()
            .zip(b)
            .map(|(p, q)| (p.0 - q.0).hypot(p.1 - q.1))
            .fold(0.0, f64::max)
    }

    #[test]
    fn rounded_corners_are_followed_within_the_amplitude() {
        let outline = rounded_rect(0.0, 0.0, 200.0, 100.0, 12.0);
        let amp = amplitude(1.0, 200.0, 100.0);
        let passes = roughen(&outline, 42.0, amp);
        assert_eq!(passes.len(), PASSES);
        for pass in &passes {
            assert!(drift(pass, &outline) <= amp * std::f64::consts::SQRT_2 + 1e-9);
        }
        assert!(outline.iter().filter(|p| p.0 > 188.0 && p.1 < 12.0).count() > 2);
    }

    #[test]
    fn passes_differ_and_the_wobble_is_smooth() {
        let outline = ellipse(0.0, 0.0, 80.0, 50.0);
        let passes = roughen(&outline, 7.0, 2.0);
        assert!(drift(&passes[0], &passes[1]) > 0.5);
        let offsets: Vec<Point> = passes[0]
            .iter()
            .zip(&outline)
            .map(|(p, q)| (p.0 - q.0, p.1 - q.1))
            .collect();
        for pair in offsets.windows(2) {
            assert!((pair[1].0 - pair[0].0).hypot(pair[1].1 - pair[0].1) < 0.6);
        }
    }

    #[test]
    fn matches_the_editor_sample_counts() {
        // roughOutline.ts gives these for the same shapes.
        assert_eq!(rounded_rect(0.0, 0.0, 200.0, 100.0, 12.0).len(), 146);
        assert_eq!(ellipse(0.0, 0.0, 80.0, 50.0).len(), 104);
        let diamond = [(50.0, 0.0), (100.0, 40.0), (50.0, 80.0), (0.0, 40.0)];
        assert_eq!(polygon(&diamond).len(), 68);
    }

    #[test]
    fn wobbles_exactly_like_the_editor() {
        // Points roughOutline.ts gives for the same rectangle and seed.
        let outline = rounded_rect(0.0, 0.0, 200.0, 100.0, 12.0);
        let passes = roughen(&outline, 42.0, amplitude(1.0, 200.0, 100.0));
        let close = |p: Point, x: f64, y: f64| (p.0 - x).abs() < 1e-9 && (p.1 - y).abs() < 1e-9;
        assert!(close(passes[0][0], 11.549958236394067, 1.7925657319372785));
        assert!(close(passes[0][77], 172.9917793146057, 100.46593568416394));
        assert!(close(passes[1][10], 51.81685634976403, 1.4973017908720836));
    }

    #[test]
    fn no_roughness_is_clean() {
        let outline = rounded_rect(0.0, 0.0, 50.0, 50.0, 6.0);
        assert_eq!(amplitude(0.0, 50.0, 50.0), 0.0);
        assert_eq!(roughen(&outline, 1.0, 0.0), vec![outline]);
    }
}
