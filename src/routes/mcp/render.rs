//! `render_board`: draws a board to a PNG on the server so an agent can see
//! what it drew. The board becomes SVG the way the editor's exporter builds
//! it (`features/export/svg.ts`), with the canvas renderer's details where
//! the two differ (corner radii, arrowheads, dashes, smooth lines), and
//! resvg rasterises that SVG with the bundled canvas fonts.

use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;

use base64::Engine;
use resvg::{tiny_skia, usvg};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};

use super::{fonts, labels, rough, McpPrincipal};
use crate::{
    assets,
    authz::BoardRole,
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

/// Longest side of a rendered image, in pixels.
pub(super) const MAX_SIDE: f64 = 2048.0;
/// Space kept around the drawing, as the editor's export (`PAD`).
const PADDING: f64 = 48.0;
/// Automatic scale never enlarges a small region more than this.
const MAX_AUTO_SCALE: f64 = 2.0;
const MAX_SCALE: f64 = 8.0;
/// The editor's export background.
const BACKGROUND: &str = "#f3efe7";
const NOTE_PADDING: f64 = 14.0;
const NOTE_DATE_SIZE: f64 = 11.0;
const FRAME_LABEL_SIZE: f64 = 13.0;
/// Images embedded in one render, to bound memory and time.
const MAX_IMAGES: usize = 40;
const MAX_IMAGE_BYTES: usize = 48 * 1024 * 1024;
const DEBUG_COLOR: &str = "#e11d48";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RegionInput {
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[schemars(description = "Width in world units; must be positive.")]
    pub width: f64,
    #[schemars(description = "Height in world units; must be positive.")]
    pub height: f64,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct RenderBoardInput {
    pub board_id: String,
    #[schemars(
        description = "World-coordinate area to draw. Omit to draw every element with 48 units of padding (or the area around elementIds)."
    )]
    pub region: Option<RegionInput>,
    #[schemars(
        description = "Pixels per world unit, up to 8. Omit to pick one automatically (at most 2). The image's long side is always capped at 2048 pixels, which lowers the scale when needed."
    )]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    pub scale: Option<f64>,
    #[schemars(
        description = "Draw only the area around these elements (and their labels), with 48 units of padding. Everything else in that area is drawn too, for context. Ignored when region is given."
    )]
    pub element_ids: Option<Vec<String>>,
    #[schemars(
        description = "Overlay each element's bounding box and ID in red, to match what you see to element IDs."
    )]
    pub debug: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Bounds {
    pub x: f64,
    pub y: f64,
    pub width: f64,
    pub height: f64,
}

impl Bounds {
    fn right(&self) -> f64 {
        self.x + self.width
    }
    fn bottom(&self) -> f64 {
        self.y + self.height
    }
    fn union(&self, other: &Bounds) -> Bounds {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Bounds {
            x,
            y,
            width: self.right().max(other.right()) - x,
            height: self.bottom().max(other.bottom()) - y,
        }
    }
    fn intersects(&self, other: &Bounds) -> bool {
        self.x <= other.right()
            && other.x <= self.right()
            && self.y <= other.bottom()
            && other.y <= self.bottom()
    }
    fn padded(&self, padding: f64) -> Bounds {
        Bounds {
            x: self.x - padding,
            y: self.y - padding,
            width: self.width + padding * 2.0,
            height: self.height + padding * 2.0,
        }
    }
}

fn number(element: &Value, key: &str) -> f64 {
    element[key]
        .as_f64()
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
}

fn text<'a>(element: &'a Value, key: &str) -> &'a str {
    element[key].as_str().unwrap_or("")
}

fn points(element: &Value) -> Vec<(f64, f64)> {
    let (x, y) = (number(element, "x"), number(element, "y"));
    element["points"]
        .as_array()
        .map(|points| {
            points
                .iter()
                .map(|p| (x + number(p, "x"), y + number(p, "y")))
                .collect()
        })
        .unwrap_or_default()
}

fn is_linear(element: &Value) -> bool {
    matches!(text(element, "type"), "line" | "arrow" | "freehand")
}

/// The element's axis-aligned box, rotation included (`getAabb` plus
/// rotated corners in the editor).
pub(super) fn element_bounds(element: &Value) -> Bounds {
    let base = if is_linear(element) {
        let pts = points(element);
        if pts.is_empty() {
            return Bounds {
                x: number(element, "x"),
                y: number(element, "y"),
                width: 1.0,
                height: 1.0,
            };
        }
        let pad = number(element, "strokeWidth") / 2.0;
        let min_x = pts.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
        let min_y = pts.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
        let max_x = pts.iter().map(|p| p.0).fold(f64::NEG_INFINITY, f64::max);
        let max_y = pts.iter().map(|p| p.1).fold(f64::NEG_INFINITY, f64::max);
        Bounds {
            x: min_x - pad,
            y: min_y - pad,
            width: (max_x - min_x + pad * 2.0).max(1.0),
            height: (max_y - min_y + pad * 2.0).max(1.0),
        }
    } else {
        Bounds {
            x: number(element, "x"),
            y: number(element, "y"),
            width: number(element, "width").max(1.0),
            height: number(element, "height").max(1.0),
        }
    };
    let rotation = number(element, "rotation");
    if rotation == 0.0 || is_linear(element) {
        return base;
    }
    let (cx, cy) = (base.x + base.width / 2.0, base.y + base.height / 2.0);
    let (sin, cos) = rotation.sin_cos();
    let corners = [
        (base.x, base.y),
        (base.right(), base.y),
        (base.right(), base.bottom()),
        (base.x, base.bottom()),
    ]
    .map(|(x, y)| {
        let (dx, dy) = (x - cx, y - cy);
        (cx + dx * cos - dy * sin, cy + dx * sin + dy * cos)
    });
    let min_x = corners.iter().map(|p| p.0).fold(f64::INFINITY, f64::min);
    let min_y = corners.iter().map(|p| p.1).fold(f64::INFINITY, f64::min);
    let max_x = corners
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let max_y = corners
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);
    Bounds {
        x: min_x,
        y: min_y,
        width: max_x - min_x,
        height: max_y - min_y,
    }
}

fn union_all<'a>(elements: impl IntoIterator<Item = &'a Value>) -> Option<Bounds> {
    elements
        .into_iter()
        .map(element_bounds)
        .reduce(|a, b| a.union(&b))
}

/// What to draw and how large.
#[derive(Debug, Clone, Copy)]
pub(super) struct View {
    pub bounds: Bounds,
    pub scale: f64,
    pub width: u32,
    pub height: u32,
}

/// Picks the world area and the scale. A requested scale is honoured up to
/// the size cap; an automatic one fills the cap, enlarging at most 2x.
pub(super) fn choose_view(
    elements: &[Value],
    region: Option<&RegionInput>,
    element_ids: Option<&[String]>,
    scale: Option<f64>,
) -> AppResult<View> {
    let bounds = if let Some(region) = region {
        let values = [region.x, region.y, region.width, region.height];
        if values
            .iter()
            .any(|v| !v.is_finite() || v.abs() > super::MAX_COORDINATE)
            || region.width <= 0.0
            || region.height <= 0.0
        {
            return Err(AppError::BadRequest(
                "region needs a finite x and y and a positive width and height.".into(),
            ));
        }
        Bounds {
            x: region.x,
            y: region.y,
            width: region.width,
            height: region.height,
        }
    } else if let Some(ids) = element_ids.filter(|ids| !ids.is_empty()) {
        let wanted: HashSet<&str> = ids.iter().map(String::as_str).collect();
        if let Some(missing) = ids.iter().find(|id| {
            !elements
                .iter()
                .any(|e| e["id"].as_str() == Some(id.as_str()))
        }) {
            return Err(AppError::BadRequest(format!(
                "No element on this board has the id \"{missing}\"."
            )));
        }
        union_all(elements.iter().filter(|e| {
            e["id"].as_str().is_some_and(|id| wanted.contains(id))
                || e["containerId"]
                    .as_str()
                    .is_some_and(|id| wanted.contains(id))
        }))
        .expect("at least one element matched")
        .padded(PADDING)
    } else {
        union_all(elements)
            .map(|b| b.padded(PADDING))
            .unwrap_or(Bounds {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            })
    };
    let long_side = bounds.width.max(bounds.height);
    let fit = MAX_SIDE / long_side;
    let scale = match scale {
        Some(scale) if !scale.is_finite() || scale <= 0.0 || scale > MAX_SCALE => {
            return Err(AppError::BadRequest(format!(
                "scale must be greater than 0 and at most {MAX_SCALE}."
            )));
        }
        Some(scale) => scale.min(fit),
        None => fit.min(MAX_AUTO_SCALE),
    };
    let width = (bounds.width * scale).round().clamp(1.0, MAX_SIDE) as u32;
    let height = (bounds.height * scale).round().clamp(1.0, MAX_SIDE) as u32;
    Ok(View {
        bounds,
        scale,
        width,
        height,
    })
}

fn esc(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            // Characters XML 1.0 cannot hold.
            c if (c as u32) < 0x20 && !matches!(c, '\t' | '\n' | '\r') => {}
            c => out.push(c),
        }
    }
    out
}

fn dash(element: &Value) -> String {
    let width = number(element, "strokeWidth");
    match text(element, "strokeStyle") {
        "dashed" => format!("{} {}", width * 5.0, width * 3.5),
        "dotted" => format!("0.1 {}", width * 2.4),
        _ => "none".into(),
    }
}

fn rotate(element: &Value) -> String {
    let rotation = number(element, "rotation");
    if rotation == 0.0 {
        return String::new();
    }
    let cx = number(element, "x") + number(element, "width") / 2.0;
    let cy = number(element, "y") + number(element, "height") / 2.0;
    format!(
        r#" transform="rotate({} {cx} {cy})""#,
        rotation.to_degrees()
    )
}

fn has_fill(element: &Value) -> bool {
    text(element, "fillStyle") != "none" && text(element, "backgroundColor") != "transparent"
}

fn fill(element: &Value, pattern_id: &str) -> String {
    if !has_fill(element) {
        return "none".into();
    }
    match text(element, "fillStyle") {
        "hachure" | "cross-hatch" => format!("url(#{pattern_id})"),
        _ => esc(text(element, "backgroundColor")),
    }
}

fn fill_pattern(element: &Value, id: &str) -> String {
    let style = text(element, "fillStyle");
    if !matches!(style, "hachure" | "cross-hatch")
        || !has_fill(element)
        || matches!(text(element, "type"), "line" | "arrow")
    {
        return String::new();
    }
    let cross = if style == "cross-hatch" {
        " M-2 5 5 -2 M2 9 9 2"
    } else {
        ""
    };
    format!(
        r#"<pattern id="{id}" width="7" height="7" patternUnits="userSpaceOnUse"><path d="M-2 2 5 9 M2 -2 9 5{cross}" fill="none" stroke="{}" stroke-width="{}"/></pattern>"#,
        esc(text(element, "backgroundColor")),
        (number(element, "strokeWidth") * 0.45).max(1.0)
    )
}

fn stroke(element: &Value) -> String {
    format!(
        r#"stroke="{}" stroke-width="{}" stroke-linecap="round" stroke-linejoin="round" stroke-dasharray="{}" opacity="{}""#,
        esc(text(element, "strokeColor")),
        number(element, "strokeWidth"),
        dash(element),
        element["opacity"].as_f64().unwrap_or(1.0)
    )
}

/// The canvas's `cornerRadius` for shapes.
fn corner_radius(width: f64, height: f64, roundness: &str) -> f64 {
    let (scale, cap) = match roundness {
        "sharp" => return 0.0,
        "soft" => (0.22, 20.0),
        _ => (0.12, 12.0),
    };
    (width.abs().min(height.abs()) * scale).min(cap)
}

/// Frames, notes and embeds use fixed radii.
fn panel_radius(element: &Value) -> f64 {
    match element["roundness"].as_str().unwrap_or("round") {
        "sharp" => 0.0,
        "soft" => 16.0,
        _ => 10.0,
    }
}

fn rect(element: &Value, radius: f64, pattern_id: &str) -> String {
    format!(
        r#"<rect x="{}" y="{}" width="{}" height="{}" rx="{radius}" fill="{}" {}{}/>"#,
        number(element, "x"),
        number(element, "y"),
        number(element, "width").max(0.0),
        number(element, "height").max(0.0),
        fill(element, pattern_id),
        stroke(element),
        rotate(element)
    )
}

/// The pen passes of a rough rectangle, ellipse or diamond (see
/// [`rough`]), or `None` when it has no roughness and draws with clean
/// geometry. The editor's `roughShapePasses`.
fn rough_passes(element: &Value) -> Option<Vec<Vec<rough::Point>>> {
    let roughness = number(element, "roughness");
    if roughness <= 0.0 {
        return None;
    }
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (number(element, "width"), number(element, "height"));
    let outline = match text(element, "type") {
        "rectangle" => {
            let roundness = element["roundness"].as_str().unwrap_or("round");
            rough::rounded_rect(x, y, w, h, corner_radius(w, h, roundness))
        }
        "ellipse" => match ellipse_arc(element) {
            Some((start, end)) => rough::polygon(&ellipse_wedge(element, start, end)),
            None => rough::ellipse(
                x + w / 2.0,
                y + h / 2.0,
                (w / 2.0).max(0.5),
                (h / 2.0).max(0.5),
            ),
        },
        "diamond" => rough::polygon(&[
            (x + w / 2.0, y),
            (x + w, y + h / 2.0),
            (x + w / 2.0, y + h),
            (x, y + h / 2.0),
        ]),
        _ => return None,
    };
    Some(rough::roughen(
        &outline,
        number(element, "seed"),
        rough::amplitude(roughness, w, h),
    ))
}

/// A rough shape: the first pass filled and stroked, the rest stroked, like
/// a marker going round twice.
fn rough_shape(element: &Value, passes: &[Vec<rough::Point>], pattern_id: &str) -> String {
    passes
        .iter()
        .enumerate()
        .map(|(i, pass)| {
            let paint = if i == 0 {
                fill(element, pattern_id)
            } else {
                "none".into()
            };
            format!(
                r#"<path d="{}" fill="{paint}" {}{}/>"#,
                rough::path_data(pass),
                stroke(element),
                rotate(element)
            )
        })
        .collect()
}

/// An ellipse's arc in radians, clockwise from 3 o'clock, or `None` for a
/// whole ellipse. The editor's `ellipseArc`.
fn ellipse_arc(element: &Value) -> Option<(f64, f64)> {
    let sweep = element.get("sweepAngle")?.as_f64()?;
    if !sweep.is_finite() || sweep >= 360.0 {
        return None;
    }
    let start = element
        .get("startAngle")
        .and_then(Value::as_f64)
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
        .to_radians();
    Some((start, start + sweep.max(1.0).to_radians()))
}

/// The corners of an ellipse's pie slice: its centre, then along the arc.
fn ellipse_wedge(element: &Value, start: f64, end: f64) -> Vec<(f64, f64)> {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (number(element, "width"), number(element, "height"));
    let (cx, cy) = (x + w / 2.0, y + h / 2.0);
    let (rx, ry) = ((w / 2.0).abs(), (h / 2.0).abs());
    let count = (((end - start).abs() / std::f64::consts::TAU) * 96.0)
        .ceil()
        .max(4.0) as usize;
    let mut points = vec![(cx, cy)];
    for i in 0..=count {
        let angle = start + (end - start) * i as f64 / count as f64;
        points.push((cx + angle.cos() * rx, cy + angle.sin() * ry));
    }
    points
}

fn ellipse(element: &Value, pattern_id: &str) -> String {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (number(element, "width"), number(element, "height"));
    if let Some((start, end)) = ellipse_arc(element) {
        let path = ellipse_wedge(element, start, end)
            .iter()
            .enumerate()
            .map(|(i, (px, py))| format!("{}{px} {py}", if i == 0 { "M" } else { " L" }))
            .collect::<String>();
        return format!(
            r#"<path d="{path} Z" fill="{}" {}{}/>"#,
            fill(element, pattern_id),
            stroke(element),
            rotate(element)
        );
    }
    format!(
        r#"<ellipse cx="{}" cy="{}" rx="{}" ry="{}" fill="{}" {}{}/>"#,
        x + w / 2.0,
        y + h / 2.0,
        (w / 2.0).max(0.5),
        (h / 2.0).max(0.5),
        fill(element, pattern_id),
        stroke(element),
        rotate(element)
    )
}

fn diamond(element: &Value, pattern_id: &str) -> String {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (number(element, "width"), number(element, "height"));
    format!(
        r#"<path d="M{} {y} L{} {} L{} {} L{x} {} Z" fill="{}" {}{}/>"#,
        x + w / 2.0,
        x + w,
        y + h / 2.0,
        x + w / 2.0,
        y + h,
        y + h / 2.0,
        fill(element, pattern_id),
        stroke(element),
        rotate(element)
    )
}

/// The editor's `elbowCornerRadius`.
fn elbow_radius(element: &Value) -> f64 {
    let width = number(element, "strokeWidth");
    match element["roundness"].as_str().unwrap_or("round") {
        "sharp" => 0.0,
        "soft" => (width * 14.0).max(36.0),
        _ => (width * 9.0).max(22.0),
    }
}

/// `elbowPathD`: an orthogonal polyline with quadratic corners.
fn elbow_path(pts: &[(f64, f64)], radius: f64) -> String {
    let Some(&(sx, sy)) = pts.first() else {
        return String::new();
    };
    let mut d = format!("M {sx} {sy}");
    if pts.len() == 1 {
        let _ = write!(d, " L {} {sy}", sx + 0.1);
        return d;
    }
    if pts.len() == 2 || radius <= 0.0 {
        for (x, y) in &pts[1..] {
            let _ = write!(d, " L {x} {y}");
        }
        return d;
    }
    for i in 1..pts.len() - 1 {
        let (prev, curr, next) = (pts[i - 1], pts[i], pts[i + 1]);
        let in_len = (curr.0 - prev.0).hypot(curr.1 - prev.1);
        let out_len = (next.0 - curr.0).hypot(next.1 - curr.1);
        let r = radius.min(in_len / 2.0).min(out_len / 2.0);
        if r <= 0.5 {
            let _ = write!(d, " L {} {}", curr.0, curr.1);
            continue;
        }
        let _ = write!(
            d,
            " L {} {} Q {} {} {} {}",
            curr.0 - (curr.0 - prev.0) / in_len * r,
            curr.1 - (curr.1 - prev.1) / in_len * r,
            curr.0,
            curr.1,
            curr.0 + (next.0 - curr.0) / out_len * r,
            curr.1 + (next.1 - curr.1) / out_len * r
        );
    }
    let (ex, ey) = pts[pts.len() - 1];
    let _ = write!(d, " L {ex} {ey}");
    d
}

/// `strokeSmoothPolyline`: quadratic curves through the midpoints.
fn smooth_path(pts: &[(f64, f64)]) -> String {
    let Some(&(sx, sy)) = pts.first() else {
        return String::new();
    };
    let mut d = format!("M {sx} {sy}");
    if pts.len() == 1 {
        let _ = write!(d, " L {} {sy}", sx + 0.1);
        return d;
    }
    for i in 1..pts.len().saturating_sub(1) {
        let (x, y) = pts[i];
        let (nx, ny) = pts[i + 1];
        let _ = write!(d, " Q {x} {y} {} {}", (x + nx) / 2.0, (y + ny) / 2.0);
    }
    let (ex, ey) = pts[pts.len() - 1];
    let _ = write!(d, " L {ex} {ey}");
    d
}

fn sharp_path(pts: &[(f64, f64)]) -> String {
    let mut d = String::new();
    for (i, (x, y)) in pts.iter().enumerate() {
        let _ = write!(d, "{}{x} {y} ", if i == 0 { "M " } else { "L " });
    }
    d
}

fn arrow_type(element: &Value) -> &str {
    element["arrowType"]
        .as_str()
        .unwrap_or(if element["routing"].as_str() == Some("elbow") {
            "elbow"
        } else {
            "round"
        })
}

/// The canvas's `drawArrowhead`: an open chevron, a filled triangle or a
/// dot.
fn arrowhead(element: &Value, from: (f64, f64), to: (f64, f64), kind: &str) -> String {
    let size = (number(element, "strokeWidth") * 4.0).max(10.0);
    let color = esc(text(element, "strokeColor"));
    if kind == "dot" {
        return format!(
            r#"<circle cx="{}" cy="{}" r="{}" fill="{color}" stroke="none"/>"#,
            to.0,
            to.1,
            (size / 3.0).max(2.0)
        );
    }
    let angle = (to.1 - from.1).atan2(to.0 - from.0);
    let spread = std::f64::consts::PI / 7.0;
    let a = (
        to.0 - size * (angle - spread).cos(),
        to.1 - size * (angle - spread).sin(),
    );
    let b = (
        to.0 - size * (angle + spread).cos(),
        to.1 - size * (angle + spread).sin(),
    );
    if kind == "triangle" {
        return format!(
            r#"<path d="M {} {} L {} {} L {} {} Z" fill="{color}" stroke="{color}" stroke-width="{}" stroke-linejoin="round"/>"#,
            to.0,
            to.1,
            a.0,
            a.1,
            b.0,
            b.1,
            number(element, "strokeWidth")
        );
    }
    format!(
        r#"<path d="M {} {} L {} {} M {} {} L {} {}" fill="none" stroke="{color}" stroke-width="{}" stroke-linecap="round"/>"#,
        to.0,
        to.1,
        a.0,
        a.1,
        to.0,
        to.1,
        b.0,
        b.1,
        number(element, "strokeWidth")
    )
}

fn linear(element: &Value) -> String {
    let pts = points(element);
    let is_arrow = text(element, "type") == "arrow";
    let d = match (is_arrow, arrow_type(element)) {
        (true, "elbow") => elbow_path(&pts, elbow_radius(element)),
        (true, "sharp") => sharp_path(&pts),
        _ => smooth_path(&pts),
    };
    let mut out = format!(
        r#"<g{}><path d="{d}" fill="none" {}/>"#,
        rotate(element),
        stroke(element)
    );
    if is_arrow && pts.len() >= 2 {
        let opacity = element["opacity"].as_f64().unwrap_or(1.0);
        let _ = write!(out, r#"<g opacity="{opacity}">"#);
        let end = element["endArrowhead"].as_str().unwrap_or("arrow");
        if end != "none" {
            out.push_str(&arrowhead(
                element,
                pts[pts.len() - 2],
                pts[pts.len() - 1],
                end,
            ));
        }
        let start = element["startArrowhead"].as_str().unwrap_or("none");
        if start != "none" {
            out.push_str(&arrowhead(element, pts[1], pts[0], start));
        }
        out.push_str("</g>");
    }
    out.push_str("</g>");
    out
}

/// Whether a stroke ends where it starts, so it outlines a closed shape.
/// The editor's `isClosedStroke`.
fn is_closed_stroke(pts: &[(f64, f64)]) -> bool {
    match (pts.first(), pts.last()) {
        (Some(first), Some(last)) if pts.len() >= 4 => {
            (last.0 - first.0).hypot(last.1 - first.1) <= 0.5
        }
        _ => false,
    }
}

fn freehand(element: &Value, pattern_id: &str) -> String {
    let pts = points(element);
    let list: Vec<String> = pts.iter().map(|(x, y)| format!("{x},{y}")).collect();
    let list = list.join(" ");
    let outline = format!(
        r#"<polyline points="{list}" fill="none" {}{}/>"#,
        stroke(element),
        rotate(element)
    );
    if pts.len() < 3 || !has_fill(element) {
        return outline;
    }
    // Bucket-fill regions are fill only: their edges are other shapes'
    // lines. A closed shape is filled and keeps its outline; an open pencil
    // stroke stays open even with an inherited fill colour.
    let region = element["fillParentId"].is_string() || element["fillClip"].is_object();
    if !region && !is_closed_stroke(&pts) {
        return outline;
    }
    let polygon = format!(
        r#"<polygon points="{list}" fill="{}" stroke="none" opacity="{}"{}/>"#,
        fill(element, pattern_id),
        element["opacity"].as_f64().unwrap_or(1.0),
        rotate(element)
    );
    if region {
        polygon
    } else {
        polygon + &outline
    }
}

/// Elements by ID, so a label can find its container.
type ById<'a> = HashMap<&'a str, &'a Value>;

/// Where text wraps: the editor's `textWrapWidth`, with slack. A stored
/// width is the measured width of the widest line, so wrapping at exactly
/// that width breaks lines on rounding or on a browser that measured a
/// little narrower. Bound text wraps where the editor's `layoutBoundText`
/// wraps it, at its container's label width.
fn wrap_width(element: &Value, by_id: &ById<'_>) -> Option<f64> {
    let width = number(element, "width");
    if let Some(container_id) = element["containerId"].as_str() {
        let room = by_id
            .get(container_id)
            .map(|container| labels::max_width(container))
            .unwrap_or(0.0);
        let wrap = room.max(width + 1.0);
        return (wrap > 1.0).then_some(wrap);
    }
    let fixed = element["autoResize"].as_bool() == Some(false);
    (fixed && width > 0.0).then_some(width + 1.0)
}

struct TextStyle<'a> {
    family: &'a str,
    bold: bool,
    italic: bool,
    underline: bool,
    size: f64,
    color: &'a str,
    line_height: f64,
}

/// Lines of text drawn from the top of their box, as the canvas does with
/// `textBaseline = "top"`.
fn text_lines(
    lines: &[String],
    style: &TextStyle<'_>,
    x: f64,
    top: f64,
    anchor: &str,
    extra: &str,
) -> String {
    // The canvas centres each line in its line box (half-leading), as the
    // editor's text box does.
    let baseline = top
        + style.size * (style.line_height - 1.0) / 2.0
        + style.size * fonts::ascent(style.family);
    let mut out = format!(
        r#"<text x="{x}" y="{baseline}" font-family="{}" font-size="{}" font-weight="{}" font-style="{}"{} fill="{}" text-anchor="{anchor}" xml:space="preserve"{extra}>"#,
        esc(fonts::svg_family(style.family)),
        style.size,
        if style.bold { 700 } else { 400 },
        if style.italic { "italic" } else { "normal" },
        if style.underline {
            r#" text-decoration="underline""#
        } else {
            ""
        },
        esc(style.color)
    );
    // Each line gets its own `y`: an empty `<tspan>` loses a relative `dy`,
    // which dropped blank lines.
    for (i, line) in lines.iter().enumerate() {
        if line.is_empty() {
            continue;
        }
        let y = baseline + i as f64 * style.size * style.line_height;
        let _ = write!(out, r#"<tspan x="{x}" y="{y}">{}</tspan>"#, esc(line));
    }
    out.push_str("</text>");
    out
}

fn text_element(element: &Value, by_id: &ById<'_>) -> String {
    let family = element["fontFamily"].as_str().unwrap_or("sans");
    let bold = text(element, "fontWeight") == "bold";
    let size = element["fontSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(20.0);
    let layout = fonts::layout(
        text(element, "text"),
        family,
        bold,
        size,
        wrap_width(element, by_id),
    );
    let (x, width) = (number(element, "x"), number(element, "width"));
    let (anchor_x, anchor) = match text(element, "textAlign") {
        "center" => (x + width / 2.0, "middle"),
        "right" => (x + width, "end"),
        _ => (x, "start"),
    };
    let style = TextStyle {
        family,
        bold,
        italic: text(element, "fontStyle") == "italic",
        underline: text(element, "textDecoration") == "underline",
        size,
        color: text(element, "strokeColor"),
        line_height: fonts::LINE_HEIGHT,
    };
    let extra = format!(
        r#" opacity="{}"{}"#,
        element["opacity"].as_f64().unwrap_or(1.0),
        rotate(element)
    );
    let mut out = String::new();
    // A label with a background (connector labels have one) hides the line
    // behind it.
    if has_fill(element) {
        let _ = write!(
            out,
            r#"<rect x="{}" y="{}" width="{}" height="{}" rx="3" fill="{}"{extra}/>"#,
            x - TEXT_BACKGROUND_PADDING,
            number(element, "y") - TEXT_BACKGROUND_PADDING / 2.0,
            width + TEXT_BACKGROUND_PADDING * 2.0,
            number(element, "height") + TEXT_BACKGROUND_PADDING,
            esc(text(element, "backgroundColor")),
        );
    }
    out.push_str(&text_lines(
        &layout.lines,
        &style,
        anchor_x,
        text_content_top(element),
        anchor,
        &extra,
    ));
    out
}

/// Top of the glyphs. A stretched free-text box keeps its letters in place
/// and stores the gap above them as `textOffsetY`.
fn text_content_top(element: &Value) -> f64 {
    let y = number(element, "y");
    if element["containerId"].as_str().is_some() {
        return y;
    }
    y + number(element, "textOffsetY").max(0.0)
}

/// Space around a text background, as the editor draws it.
const TEXT_BACKGROUND_PADDING: f64 = 4.0;

fn note(element: &Value, pattern_id: &str) -> String {
    let mut out = rect(element, panel_radius(element), pattern_id);
    let family = element["fontFamily"].as_str().unwrap_or("sans");
    let bold = text(element, "fontWeight") == "bold";
    let size = element["fontSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(20.0);
    let max_width = (number(element, "width") - NOTE_PADDING * 2.0).max(8.0);
    let layout = fonts::layout(text(element, "text"), family, bold, size, Some(max_width));
    let style = TextStyle {
        family,
        bold,
        italic: text(element, "fontStyle") == "italic",
        underline: text(element, "textDecoration") == "underline",
        size,
        color: "#1c1917",
        line_height: 1.35,
    };
    out.push_str(&text_lines(
        &layout.lines,
        &style,
        number(element, "x") + NOTE_PADDING,
        number(element, "y") + NOTE_PADDING,
        "start",
        &rotate(element),
    ));
    if let Some(date) = element["createdAt"].as_str() {
        let _ = write!(
            out,
            r##"<text x="{}" y="{}" font-family="Geist" font-size="{NOTE_DATE_SIZE}" fill="#1c1917" fill-opacity="0.55" text-anchor="end"{}>{}</text>"##,
            number(element, "x") + number(element, "width") - NOTE_PADDING,
            number(element, "y") + number(element, "height") - 10.0,
            rotate(element),
            esc(date)
        );
    }
    out
}

/// The strip across a code block's top that names its language, and the
/// spacing around its code, as the UI draws them (`CODE_HEADER`...).
const CODE_HEADER: f64 = 28.0;
const CODE_PADDING: f64 = 16.0;
const CODE_LINE_HEIGHT: f64 = 1.5;
const CODE_TAB: &str = "    ";

/// Background, header, border, label and text colours of a code block.
fn code_palette(theme: &str) -> [&'static str; 5] {
    if theme == "light" {
        ["#f6faf8", "#e9f2ee", "#cfe2d9", "#5b756b", "#1c2b25"]
    } else {
        ["#11201b", "#0c1814", "#1f3a31", "#7fa396", "#e3ede8"]
    }
}

fn code_language_name(language: &str) -> &'static str {
    match language {
        "javascript" => "JavaScript",
        "typescript" => "TypeScript",
        "json" => "JSON",
        "python" => "Python",
        "sql" => "SQL",
        "bash" => "Shell",
        "yaml" => "YAML",
        "rust" => "Rust",
        "go" => "Go",
        "java" => "Java",
        "html" => "HTML",
        "css" => "CSS",
        _ => "Plain text",
    }
}

/// The code as the board lays it out: tabs as four spaces, and long lines
/// wrapped at the character that no longer fits.
fn code_rows(code: &str, columns: usize) -> Vec<String> {
    let columns = columns.max(1);
    let mut rows = Vec::new();
    for line in code.replace('\t', CODE_TAB).split('\n') {
        let chars: Vec<char> = line.chars().collect();
        if chars.is_empty() {
            rows.push(String::new());
            continue;
        }
        for chunk in chars.chunks(columns) {
            rows.push(chunk.iter().collect());
        }
    }
    rows
}

/// The width of one character of a code block's monospaced font.
fn code_char_width(font_size: f64) -> f64 {
    fonts::Measure::new("mono", false, font_size).width(&"M".repeat(40)) / 40.0
}

fn code_columns(width: f64, font_size: f64) -> usize {
    ((width - CODE_PADDING * 2.0).max(8.0) / code_char_width(font_size).max(0.1)).floor() as usize
}

/// The height that shows every line of a code block, as the board fits it.
pub(super) fn code_block_height(code: &str, width: f64, font_size: f64) -> f64 {
    let rows = code_rows(code, code_columns(width, font_size)).len().max(1);
    CODE_HEADER + CODE_PADDING * 1.75 + rows as f64 * font_size * CODE_LINE_HEIGHT
}

/// A code block in its own colours. The server image draws the code in one
/// colour; the board also colours it by language.
fn code_block(element: &Value) -> String {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (
        number(element, "width").max(0.0),
        number(element, "height").max(0.0),
    );
    let size = element["fontSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(14.0);
    let [background, header, border, label, ink] = code_palette(text(element, "codeTheme"));
    let radius = panel_radius(element);
    let columns = code_columns(w, size);
    let line_height = size * CODE_LINE_HEIGHT;
    let top = y + CODE_HEADER + CODE_PADDING * 0.75;
    let clip = format!(
        "code-{}",
        text(element, "id")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect::<String>()
    );
    let mut out = format!(
        r#"<g opacity="{}"{}><clipPath id="{clip}"><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}"/></clipPath><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}" fill="{background}"/><g clip-path="url(#{clip})"><rect x="{x}" y="{y}" width="{w}" height="{CODE_HEADER}" fill="{header}"/><rect x="{x}" y="{}" width="{w}" height="1" fill="{border}"/><text x="{}" y="{}" font-family="Geist" font-size="11" font-weight="500" fill="{label}">{}</text>"#,
        element["opacity"].as_f64().unwrap_or(1.0),
        rotate(element),
        y + CODE_HEADER - 1.0,
        x + CODE_PADDING,
        y + CODE_HEADER / 2.0 + 4.0,
        code_language_name(text(element, "language")),
    );
    for (index, row) in code_rows(text(element, "text"), columns).iter().enumerate() {
        if row.trim().is_empty() {
            continue;
        }
        let baseline = top + index as f64 * line_height + (line_height - size) / 2.0 + size * 0.8;
        if baseline - size > y + h {
            break;
        }
        let _ = write!(
            out,
            r#"<text x="{}" y="{baseline}" font-family="Geist Mono" font-size="{size}" fill="{ink}" xml:space="preserve">{}</text>"#,
            x + CODE_PADDING,
            esc(row)
        );
    }
    let _ = write!(
        out,
        r#"</g><rect x="{}" y="{}" width="{}" height="{}" rx="{radius}" fill="none" stroke="{border}" stroke-width="1"/></g>"#,
        x + 0.5,
        y + 0.5,
        (w - 1.0).max(0.0),
        (h - 1.0).max(0.0),
    );
    out
}

/// Spacing in a table cell and its line height, as the UI's
/// `TABLE_CELL_PADDING` and `TABLE_LINE_HEIGHT`.
const TABLE_CELL_PADDING: f64 = 8.0;
const TABLE_LINE_HEIGHT: f64 = 1.4;

/// A table's rows and columns as the board lays them out.
pub(super) struct TableLayout {
    /// Left edge of each column, then the right edge of the last.
    pub column_edges: Vec<f64>,
    /// Top edge of each row, then the bottom edge of the last.
    pub row_edges: Vec<f64>,
    /// Each cell's text, wrapped to its column.
    pub lines: Vec<Vec<Vec<String>>>,
}

fn table_has_header(element: &Value) -> bool {
    element["headerRow"].as_bool() != Some(false)
        && element["cells"]
            .as_array()
            .is_some_and(|rows| rows.len() > 1)
}

/// Lays out a table from its cells, column widths and font size. A row is
/// as tall as its tallest cell.
pub(super) fn table_layout(element: &Value) -> TableLayout {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let size = element["fontSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(16.0);
    let widths: Vec<f64> = element["columnWidths"]
        .as_array()
        .map(|w| w.iter().filter_map(Value::as_f64).collect())
        .unwrap_or_default();
    let header = table_has_header(element);
    let line_height = size * TABLE_LINE_HEIGHT;
    let mut column_edges = vec![x];
    for width in &widths {
        column_edges.push(column_edges.last().copied().unwrap_or(x) + width);
    }
    let mut row_edges = vec![y];
    let mut lines = Vec::new();
    for (row_index, row) in element["cells"]
        .as_array()
        .map(Vec::as_slice)
        .unwrap_or_default()
        .iter()
        .enumerate()
    {
        let bold = header && row_index == 0;
        let row_lines: Vec<Vec<String>> = widths
            .iter()
            .enumerate()
            .map(|(col, width)| {
                let cell = row[col].as_str().unwrap_or("");
                let max = (width - TABLE_CELL_PADDING * 2.0).max(1.0);
                let wrapped = fonts::layout(cell, "sans", bold, size, Some(max)).lines;
                if wrapped.is_empty() {
                    vec![String::new()]
                } else {
                    wrapped
                }
            })
            .collect();
        let tallest = row_lines.iter().map(Vec::len).max().unwrap_or(1).max(1);
        row_edges.push(
            row_edges.last().copied().unwrap_or(y)
                + tallest as f64 * line_height
                + TABLE_CELL_PADDING * 2.0,
        );
        lines.push(row_lines);
    }
    TableLayout {
        column_edges,
        row_edges,
        lines,
    }
}

/// A table: a shaded header band, the grid, and each cell's wrapped text.
fn table_element(element: &Value) -> String {
    let layout = table_layout(element);
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (
        number(element, "width").max(0.0),
        number(element, "height").max(0.0),
    );
    let size = element["fontSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(16.0);
    let line_height = size * TABLE_LINE_HEIGHT;
    let header = table_has_header(element);
    let ink = esc(text(element, "strokeColor"));
    let background = match text(element, "backgroundColor") {
        "" | "transparent" => "none".to_owned(),
        color => esc(color),
    };
    let radius = if text(element, "roundness") == "sharp" {
        0.0
    } else {
        6.0
    };
    let clip = format!(
        "table-{}",
        text(element, "id")
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '-' || *c == '_')
            .collect::<String>()
    );
    let mut out = format!(
        r#"<g opacity="{}"{}><clipPath id="{clip}"><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}"/></clipPath><rect x="{x}" y="{y}" width="{w}" height="{h}" rx="{radius}" fill="{background}"/><g clip-path="url(#{clip})">"#,
        element["opacity"].as_f64().unwrap_or(1.0),
        rotate(element),
    );
    if header {
        if let Some(bottom) = layout.row_edges.get(1) {
            let _ = write!(
                out,
                r#"<rect x="{x}" y="{y}" width="{w}" height="{}" fill="{ink}" fill-opacity="0.08"/>"#,
                bottom - y
            );
        }
    }
    let mut grid = String::new();
    let inner = |edges: &[f64]| edges[1..edges.len().saturating_sub(1).max(1)].to_vec();
    for edge in inner(&layout.column_edges) {
        let _ = write!(grid, "M{edge} {y}V{}", y + h);
    }
    for edge in inner(&layout.row_edges) {
        let _ = write!(grid, "M{x} {edge}H{}", x + w);
    }
    if !grid.is_empty() {
        let _ = write!(
            out,
            r#"<path d="{grid}" fill="none" stroke="{ink}" stroke-opacity="0.35" stroke-width="1"/>"#
        );
    }
    let baseline = (line_height - size) / 2.0 + size * 0.8;
    for (row_index, row) in layout.lines.iter().enumerate() {
        let weight = if header && row_index == 0 { 700 } else { 400 };
        for (col, cell_lines) in row.iter().enumerate() {
            let left = layout.column_edges[col] + TABLE_CELL_PADDING;
            let top = layout.row_edges[row_index] + TABLE_CELL_PADDING;
            for (index, line) in cell_lines.iter().enumerate() {
                if line.is_empty() {
                    continue;
                }
                let _ = write!(
                    out,
                    r#"<text x="{left}" y="{}" font-family="Geist" font-size="{size}" font-weight="{weight}" fill="{ink}">{}</text>"#,
                    top + baseline + index as f64 * line_height,
                    esc(line)
                );
            }
        }
    }
    let _ = write!(
        out,
        r#"</g><rect x="{}" y="{}" width="{}" height="{}" rx="{radius}" fill="none" stroke="{ink}" stroke-opacity="0.6" stroke-width="1"/></g>"#,
        x + 0.5,
        y + 0.5,
        (w - 1.0).max(0.0),
        (h - 1.0).max(0.0),
    );
    out
}

fn frame(element: &Value, pattern_id: &str) -> String {
    format!(
        r#"{}<text x="{}" y="{}" font-family="Geist" font-size="{FRAME_LABEL_SIZE}" font-weight="500" fill="{}" opacity="{}"{}>{}</text>"#,
        rect(element, panel_radius(element), pattern_id),
        number(element, "x"),
        number(element, "y") - 6.0 - FRAME_LABEL_SIZE * 0.2,
        esc(text(element, "strokeColor")),
        element["opacity"].as_f64().unwrap_or(1.0),
        rotate(element),
        esc(text(element, "name"))
    )
}

fn image_href(mime: &str, bytes: &[u8]) -> String {
    format!(
        "data:{mime};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

/// `svgMarkup`: icons that follow the stroke colour resolve `currentColor`
/// from a `color` on their root.
fn svg_markup(element: &Value) -> String {
    let svg = text(element, "svg");
    if element["icon"]["color"].as_str() != Some("stroke") {
        return svg.to_owned();
    }
    match svg.strip_prefix("<svg") {
        Some(rest) => format!(
            r#"<svg color="{}"{rest}"#,
            esc(text(element, "strokeColor"))
        ),
        None => svg.to_owned(),
    }
}

fn embedded_image(element: &Value, href: &str) -> String {
    format!(
        r#"<image x="{}" y="{}" width="{}" height="{}" preserveAspectRatio="none" href="{}" opacity="{}"{}/>"#,
        number(element, "x"),
        number(element, "y"),
        number(element, "width").max(0.0),
        number(element, "height").max(0.0),
        esc(href),
        element["opacity"].as_f64().unwrap_or(1.0),
        rotate(element)
    )
}

fn element_svg(
    element: &Value,
    pattern_id: &str,
    images: &HashMap<String, String>,
    by_id: &ById<'_>,
) -> String {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (w, h) = (number(element, "width"), number(element, "height"));
    if let Some(passes) = rough_passes(element) {
        return rough_shape(element, &passes, pattern_id);
    }
    match text(element, "type") {
        "rectangle" => {
            let roundness = element["roundness"].as_str().unwrap_or("round");
            rect(element, corner_radius(w, h, roundness), pattern_id)
        }
        "ellipse" => ellipse(element, pattern_id),
        "diamond" => diamond(element, pattern_id),
        "line" | "arrow" => linear(element),
        "freehand" => freehand(element, pattern_id),
        "text" => text_element(element, by_id),
        "note" => note(element, pattern_id),
        "code" => code_block(element),
        "table" => table_element(element),
        "frame" => frame(element, pattern_id),
        "embed" => format!(
            r#"{}<text x="{}" y="{}" font-family="Geist" font-size="12" font-weight="500" fill="{}"{}>{}</text>"#,
            rect(element, panel_radius(element), pattern_id),
            x + 8.0,
            y + 18.0,
            esc(text(element, "strokeColor")),
            rotate(element),
            esc(element["url"]
                .as_str()
                .filter(|u| !u.is_empty())
                .unwrap_or("Web embed"))
        ),
        "image" => match images.get(text(element, "assetId")) {
            Some(href) => embedded_image(element, href),
            None => format!(
                r##"<rect x="{x}" y="{y}" width="{}" height="{}" fill="#e7e5e4"{}/>"##,
                w.max(0.0),
                h.max(0.0),
                rotate(element)
            ),
        },
        "svg" => embedded_image(
            element,
            &image_href("image/svg+xml", svg_markup(element).as_bytes()),
        ),
        _ => String::new(),
    }
}

/// The frame that clips `element`, as in Excalidraw: its contents are cut
/// off at its edge. An arrow bound to something outside its frame is left
/// whole, so connectors between frames still reach both ends. An arrow's
/// label follows its arrow, so a label sitting in the gap between two frames
/// is still drawn. The editor's `clippingFrame`.
fn clipping_frame<'a>(element: &Value, by_id: &ById<'a>) -> Option<&'a Value> {
    if text(element, "type") == "frame" {
        return None;
    }
    if let Some(container) = element["containerId"].as_str().and_then(|id| by_id.get(id)) {
        if text(container, "type") == "arrow" {
            return clipping_frame(container, by_id);
        }
    }
    let frame = *by_id.get(element["frameId"].as_str()?)?;
    if text(frame, "type") != "frame" {
        return None;
    }
    if text(element, "type") == "arrow" {
        for key in ["startBinding", "endBinding"] {
            let Some(target_id) = element[key]["elementId"].as_str() else {
                continue;
            };
            if let Some(target) = by_id.get(target_id) {
                if target["frameId"].as_str() != frame["id"].as_str() {
                    return None;
                }
            }
        }
    }
    Some(frame)
}

/// A clip path id for a frame: its element id with anything unsafe removed.
fn frame_clip_id(frame: &Value) -> String {
    let id: String = text(frame, "id")
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
        .collect();
    format!("frame-clip-{id}")
}

/// Red boxes and IDs over every element, sized in screen pixels.
fn debug_overlay(elements: &[&Value], scale: f64) -> String {
    let px = 1.0 / scale;
    let size = 11.0 * px;
    let mut out = String::from(r#"<g data-debug="true">"#);
    for element in elements {
        let Some(id) = element["id"].as_str() else {
            continue;
        };
        let b = element_bounds(element);
        let _ = write!(
            out,
            r#"<rect x="{}" y="{}" width="{}" height="{}" fill="none" stroke="{DEBUG_COLOR}" stroke-width="{px}" stroke-dasharray="{} {}"/>"#,
            b.x,
            b.y,
            b.width,
            b.height,
            4.0 * px,
            3.0 * px
        );
        let label_width = fonts::Measure::new("mono", false, size).width(id) + 6.0 * px;
        let (lx, ly) = (b.x, b.y - size * 1.4);
        let _ = write!(
            out,
            r##"<rect x="{lx}" y="{ly}" width="{label_width}" height="{}" fill="{DEBUG_COLOR}" opacity="0.9"/><text x="{}" y="{}" font-family="Geist Mono" font-size="{size}" fill="#ffffff">{}</text>"##,
            size * 1.4,
            lx + 3.0 * px,
            ly + size * 1.05,
            esc(id)
        );
    }
    out.push_str("</g>");
    out
}

/// The board as an SVG document covering `view`, elements in z order.
pub(super) fn board_svg(
    elements: &[Value],
    view: &View,
    images: &HashMap<String, String>,
    debug: bool,
) -> String {
    board_svg_with_background(elements, view, images, debug, Some(BACKGROUND))
}

/// [`board_svg`] with a chosen paper colour, or none for a transparent image.
fn board_svg_with_background(
    elements: &[Value],
    view: &View,
    images: &HashMap<String, String>,
    debug: bool,
    background: Option<&str>,
) -> String {
    let b = view.bounds;
    let mut visible: Vec<&Value> = elements
        .iter()
        .filter(|element| {
            // Frame names sit above the frame.
            let bounds = element_bounds(element).padded(24.0);
            bounds.intersects(&b)
        })
        .collect();
    visible.sort_by(|a, z| number(a, "zIndex").total_cmp(&number(z, "zIndex")));
    let by_id: ById<'_> = elements
        .iter()
        .filter_map(|element| Some((element["id"].as_str()?, element)))
        .collect();
    let mut defs = String::new();
    let mut body = String::new();
    let mut clips = HashSet::new();
    for (index, element) in visible.iter().enumerate() {
        let pattern_id = format!("fill-pattern-{index}");
        defs.push_str(&fill_pattern(element, &pattern_id));
        let svg = element_svg(element, &pattern_id, images, &by_id);
        match clipping_frame(element, &by_id) {
            Some(frame) if !svg.is_empty() => {
                let id = frame_clip_id(frame);
                if clips.insert(id.clone()) {
                    let _ = write!(
                        defs,
                        r#"<clipPath id="{id}"><rect x="{}" y="{}" width="{}" height="{}" rx="{}"{}/></clipPath>"#,
                        number(frame, "x"),
                        number(frame, "y"),
                        number(frame, "width").max(0.0),
                        number(frame, "height").max(0.0),
                        panel_radius(frame),
                        rotate(frame)
                    );
                }
                let _ = write!(body, r#"<g clip-path="url(#{id})">{svg}</g>"#);
            }
            _ => body.push_str(&svg),
        }
        body.push('\n');
    }
    let overlay = if debug {
        debug_overlay(&visible, view.scale)
    } else {
        String::new()
    };
    let paper = background
        .map(|fill| {
            format!(
                r#"<rect x="{}" y="{}" width="{}" height="{}" fill="{fill}"/>"#,
                b.x, b.y, b.width, b.height
            )
        })
        .unwrap_or_default();
    format!(
        r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="{} {} {} {}" width="{}" height="{}">{paper}<defs>{defs}</defs>{body}{overlay}</svg>"#,
        b.x, b.y, b.width, b.height, view.width, view.height
    )
}

/// Rasterises SVG from [`board_svg`] to PNG bytes.
pub(super) fn rasterize(svg: &str, view: &View) -> AppResult<Vec<u8>> {
    let options = usvg::Options::default();
    let resolvers = usvg::Resolvers {
        font: &*fonts::RESOLVER,
        ..usvg::Resolvers::default()
    };
    let tree = usvg::Tree::from_str(svg, &options, &resolvers)
        .map_err(|error| AppError::Internal(anyhow::anyhow!("render_board SVG: {error}")))?;
    let mut pixmap = tiny_skia::Pixmap::new(view.width, view.height)
        .ok_or_else(|| AppError::Internal(anyhow::anyhow!("render_board: empty image")))?;
    let size = tree.size();
    let transform = tiny_skia::Transform::from_scale(
        view.width as f32 / size.width(),
        view.height as f32 / size.height(),
    );
    resvg::render(&tree, transform, &mut pixmap.as_mut());
    pixmap
        .encode_png()
        .map_err(|error| AppError::Internal(anyhow::anyhow!("render_board PNG: {error}")))
}

/// Loads the images on screen that belong to this board, as data URLs.
async fn load_images(
    app: &AppState,
    board_id: &str,
    elements: &[Value],
    view: &View,
) -> HashMap<String, String> {
    let mut images = HashMap::new();
    let mut total = 0;
    let wanted: Vec<&str> = elements
        .iter()
        .filter(|e| e["type"] == "image" && element_bounds(e).intersects(&view.bounds))
        .filter_map(|e| e["assetId"].as_str())
        .collect::<HashSet<_>>()
        .into_iter()
        .take(MAX_IMAGES)
        .collect();
    for asset_id in wanted {
        // Only assets stored for this board: an element cannot pull in an
        // image from a board the caller cannot open.
        let owned = assets::asset_board_ids(&app.db, asset_id)
            .await
            .is_ok_and(|boards| boards.iter().any(|id| id == board_id));
        if !owned {
            continue;
        }
        let Ok(Some(asset)) = assets::read_asset(&app.db, &app.config, asset_id).await else {
            continue;
        };
        total += asset.buffer.len();
        if total > MAX_IMAGE_BYTES {
            break;
        }
        images.insert(
            asset_id.to_owned(),
            image_href(&asset.mime_type, &asset.buffer),
        );
    }
    images
}

/// Dashboard thumbnail size in pixels: twice the 320x145 card, for sharp
/// previews on high-density screens.
pub(crate) const THUMBNAIL_WIDTH: u32 = 640;
pub(crate) const THUMBNAIL_HEIGHT: u32 = 290;
/// Space kept clear around the drawing, in thumbnail pixels.
const THUMBNAIL_PADDING: f64 = 36.0;

/// Fits every element into the thumbnail, centred, without enlarging a small
/// drawing past 2x. `None` when the board has nothing to draw.
fn thumbnail_view(elements: &[Value]) -> Option<View> {
    let content = union_all(elements)?;
    let width = f64::from(THUMBNAIL_WIDTH);
    let height = f64::from(THUMBNAIL_HEIGHT);
    let scale = ((width - THUMBNAIL_PADDING * 2.0) / content.width.max(1.0))
        .min((height - THUMBNAIL_PADDING * 2.0) / content.height.max(1.0))
        .min(MAX_AUTO_SCALE);
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let world_width = width / scale;
    let world_height = height / scale;
    Some(View {
        bounds: Bounds {
            x: content.x + content.width / 2.0 - world_width / 2.0,
            y: content.y + content.height / 2.0 - world_height / 2.0,
            width: world_width,
            height: world_height,
        },
        scale,
        width: THUMBNAIL_WIDTH,
        height: THUMBNAIL_HEIGHT,
    })
}

/// Renders a board's dashboard thumbnail as a PNG with a transparent
/// background, so the card's own paper colour shows through. `None` for an
/// empty board. The caller checks the user's access first.
pub(crate) async fn render_thumbnail(
    app: &AppState,
    board_id: &str,
    elements: Vec<Value>,
) -> AppResult<Option<Vec<u8>>> {
    let Some(view) = thumbnail_view(&elements) else {
        return Ok(None);
    };
    let images = load_images(app, board_id, &elements, &view).await;
    let png = tokio::task::spawn_blocking(move || {
        let svg = board_svg_with_background(&elements, &view, &images, false, None);
        rasterize(&svg, &view)
    })
    .await
    .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))??;
    Ok(Some(png))
}

pub(super) struct Rendered {
    pub png: Vec<u8>,
    pub summary: Value,
}

pub(super) async fn render_board(
    app: &AppState,
    principal: &McpPrincipal,
    input: RenderBoardInput,
) -> AppResult<Rendered> {
    crate::routes::mcp::require_ai_board_role(
        &app.db,
        &input.board_id,
        &principal.user_id,
        BoardRole::Viewer,
    )
    .await?;
    let snapshot = collaboration::load_snapshot(app, &input.board_id).await?;
    let view = choose_view(
        &snapshot.elements,
        input.region.as_ref(),
        input.element_ids.as_deref(),
        input.scale,
    )?;
    let images = load_images(app, &input.board_id, &snapshot.elements, &view).await;
    let debug = input.debug.unwrap_or(false);
    let elements = snapshot.elements;
    let png = tokio::task::spawn_blocking(move || {
        let svg = board_svg(&elements, &view, &images, debug);
        rasterize(&svg, &view)
    })
    .await
    .map_err(|error| AppError::Internal(anyhow::anyhow!(error)))??;
    Ok(Rendered {
        png,
        summary: json!({
            "boardId": input.board_id,
            "revision": snapshot.revision,
            "region": {
                "x": view.bounds.x,
                "y": view.bounds.y,
                "width": view.bounds.width,
                "height": view.bounds.height,
            },
            "scale": view.scale,
            "width": view.width,
            "height": view.height,
        }),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(id: &str, kind: &str, x: f64, y: f64, w: f64, h: f64) -> Value {
        json!({
            "id": id, "type": kind, "x": x, "y": y, "width": w, "height": h,
            "rotation": 0, "strokeColor": "#1c1917", "backgroundColor": "#ccfbf1",
            "strokeWidth": 2, "opacity": 1, "fillStyle": "solid", "strokeStyle": "solid",
            "roundness": "round", "roughness": 0, "seed": 1, "groupId": null,
            "zIndex": 1, "locked": false,
        })
    }

    #[test]
    fn tables_draw_their_header_grid_and_cells() {
        let mut table = shape("t1", "table", 0.0, 0.0, 240.0, 60.0);
        table["cells"] = json!([["Service", "RPS"], ["API <v2>", "12 000"]]);
        table["columnWidths"] = json!([140, 100]);
        table["fontSize"] = json!(16);
        let layout = table_layout(&table);
        assert_eq!(layout.column_edges, vec![0.0, 140.0, 240.0]);
        // One line per row: 16 * 1.4 + 2 * 8.
        let row = 16.0 * 1.4 + 16.0;
        assert_eq!(layout.row_edges, vec![0.0, row, row * 2.0]);
        let svg = table_element(&table);
        assert!(svg.contains(r##"font-weight="700" fill="#1c1917">Service</text>"##));
        assert!(svg.contains(">API &lt;v2&gt;</text>"));
        assert!(svg.contains(r#"fill-opacity="0.08""#));
        let view = thumbnail_view(std::slice::from_ref(&table)).unwrap();
        let board = board_svg(&[table], &view, &HashMap::new(), false);
        assert!(!rasterize(&board, &view).unwrap().is_empty());
    }

    #[test]
    fn code_rows_wrap_like_the_board() {
        assert_eq!(
            code_rows("const answer = 42;\n\n\tok", 10),
            vec!["const answ", "er = 42;", "", "    ok"]
        );
    }

    #[test]
    fn code_blocks_draw_their_header_and_code() {
        let mut block = shape("c1", "code", 0.0, 0.0, 420.0, 100.0);
        block["text"] = json!("let x = <1>;\nfn main() {\n    println!(\"hi\");\n}");
        block["language"] = json!("rust");
        block["fontSize"] = json!(14);
        block["codeTheme"] = json!("light");
        let svg = code_block(&block);
        assert!(svg.contains(">Rust</text>"));
        assert!(svg.contains("fill=\"#f6faf8\""));
        assert!(svg.contains(r#"font-family="Geist Mono""#));
        assert!(svg.contains("let x = &lt;1&gt;;"));
        // The whole board renders it too.
        let view = thumbnail_view(std::slice::from_ref(&block)).unwrap();
        let svg = board_svg(&[block], &view, &HashMap::new(), false);
        assert!(svg.contains(">Rust</text>"));
        assert!(!rasterize(&svg, &view).unwrap().is_empty());
    }

    #[test]
    fn thumbnail_fits_and_centres_the_drawing() {
        assert!(thumbnail_view(&[]).is_none());
        // Wide drawing: limited by width.
        let elements = vec![shape("a", "rectangle", 0.0, 0.0, 1136.0, 100.0)];
        let view = thumbnail_view(&elements).unwrap();
        assert_eq!(
            (view.width, view.height),
            (THUMBNAIL_WIDTH, THUMBNAIL_HEIGHT)
        );
        assert!((view.scale - 0.5).abs() < 1e-9);
        assert!((view.bounds.x + 72.0).abs() < 1e-9);
        assert!((view.bounds.y + view.bounds.height / 2.0 - 50.0).abs() < 1e-9);
        // A tiny drawing is enlarged at most 2x.
        let small = vec![shape("b", "rectangle", 10.0, 10.0, 20.0, 20.0)];
        assert!((thumbnail_view(&small).unwrap().scale - MAX_AUTO_SCALE).abs() < 1e-9);
    }

    #[test]
    fn thumbnail_svg_has_no_paper() {
        let elements = vec![shape("a", "rectangle", 0.0, 0.0, 100.0, 100.0)];
        let view = thumbnail_view(&elements).unwrap();
        let svg = board_svg_with_background(&elements, &view, &HashMap::new(), false, None);
        assert!(!svg.contains(BACKGROUND));
        assert!(board_svg(&elements, &view, &HashMap::new(), false).contains(BACKGROUND));
        let png = rasterize(&svg, &view).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
    }

    fn label(id: &str, container: &str, text: &str, x: f64, y: f64, w: f64) -> Value {
        let mut label = shape(id, "text", x, y, w, 26.0);
        label["text"] = json!(text);
        label["fontSize"] = json!(20);
        label["fontFamily"] = json!("sans");
        label["fontWeight"] = json!("normal");
        label["fontStyle"] = json!("normal");
        label["textAlign"] = json!("center");
        label["containerId"] = json!(container);
        label["zIndex"] = json!(2);
        label
    }

    fn arrow(id: &str, from: (f64, f64), to: (f64, f64)) -> Value {
        let mut arrow = shape(id, "arrow", from.0, from.1, to.0 - from.0, 1.0);
        arrow["points"] = json!([{"x": 0, "y": 0}, {"x": to.0 - from.0, "y": to.1 - from.1}]);
        arrow["startArrowhead"] = json!("none");
        arrow["endArrowhead"] = json!("arrow");
        arrow["startBinding"] = Value::Null;
        arrow["endBinding"] = Value::Null;
        arrow["zIndex"] = json!(3);
        arrow
    }

    fn pixel(png: &[u8], x: u32, y: u32) -> [u8; 4] {
        let pixmap = tiny_skia::Pixmap::decode_png(png).expect("valid PNG");
        let p = pixmap.pixel(x, y).expect("pixel in range").demultiply();
        [p.red(), p.green(), p.blue(), p.alpha()]
    }

    #[test]
    fn the_default_view_is_the_drawing_plus_padding_at_up_to_2x() {
        let elements = vec![shape("a", "rectangle", 100.0, 100.0, 200.0, 100.0)];
        let view = choose_view(&elements, None, None, None).unwrap();
        assert_eq!(
            view.bounds,
            Bounds {
                x: 52.0,
                y: 52.0,
                width: 296.0,
                height: 196.0
            }
        );
        assert_eq!(view.scale, 2.0);
        assert_eq!((view.width, view.height), (592, 392));
    }

    #[test]
    fn large_boards_and_requested_scales_are_capped_at_2048_pixels() {
        let elements = vec![shape("a", "rectangle", 0.0, 0.0, 10_000.0, 2_000.0)];
        let view = choose_view(&elements, None, None, None).unwrap();
        assert_eq!(view.width, 2048);
        assert!(view.height < 2048);
        let region = RegionInput {
            x: 0.0,
            y: 0.0,
            width: 1000.0,
            height: 500.0,
        };
        let view = choose_view(&elements, Some(&region), None, Some(4.0)).unwrap();
        assert_eq!((view.width, view.height), (2048, 1024));
        let view = choose_view(&elements, Some(&region), None, Some(0.5)).unwrap();
        assert_eq!((view.width, view.height), (500, 250));
        assert!(choose_view(&elements, Some(&region), None, Some(0.0)).is_err());
        let empty = RegionInput {
            x: 0.0,
            y: 0.0,
            width: 0.0,
            height: 5.0,
        };
        assert!(choose_view(&elements, Some(&empty), None, None).is_err());
    }

    #[test]
    fn element_ids_frame_those_elements_and_their_labels() {
        let elements = vec![
            shape("a", "rectangle", 0.0, 0.0, 100.0, 50.0),
            shape("b", "rectangle", 1000.0, 1000.0, 100.0, 50.0),
            label("a-label", "a", "Wide label under a", -50.0, 60.0, 200.0),
        ];
        let ids = vec!["a".to_owned()];
        let view = choose_view(&elements, None, Some(&ids), None).unwrap();
        assert_eq!(view.bounds.x, -50.0 - PADDING);
        assert_eq!(view.bounds.bottom(), 86.0 + PADDING);
        let missing = vec!["nope".to_owned()];
        assert!(choose_view(&elements, None, Some(&missing), None).is_err());
    }

    #[test]
    fn a_known_board_renders_its_fills_text_and_arrows() {
        let elements = vec![
            shape("kafka", "rectangle", 0.0, 0.0, 180.0, 90.0),
            label("kafka-label", "kafka", "Regional Kafka", 16.0, 32.0, 148.0),
            shape("flink", "ellipse", 300.0, 0.0, 180.0, 90.0),
            arrow("edge", (180.0, 45.0), (300.0, 45.0)),
        ];
        let view = choose_view(&elements, None, None, Some(1.0)).unwrap();
        let svg = board_svg(&elements, &view, &HashMap::new(), false);
        assert!(svg.contains(">Regional Kafka</tspan>"));
        let png = rasterize(&svg, &view).unwrap();
        assert_eq!(&png[1..4], b"PNG");
        assert_eq!((view.width, view.height), (576, 186));
        let at =
            |x: f64, y: f64| pixel(&png, (x - view.bounds.x) as u32, (y - view.bounds.y) as u32);
        // Background outside the drawing, the shapes' fill inside them.
        assert_eq!(at(-40.0, -40.0), [0xf3, 0xef, 0xe7, 255]);
        assert_eq!(at(10.0, 80.0), [0xcc, 0xfb, 0xf1, 255]);
        assert_eq!(at(390.0, 80.0), [0xcc, 0xfb, 0xf1, 255]);
        // The arrow's line between the shapes is dark.
        let line = at(240.0, 45.0);
        assert!(line[0] < 80 && line[1] < 80, "{line:?}");
        // The label draws dark glyph pixels in the middle of the box.
        let mut dark = 0;
        for x in 30..150 {
            for y in 34..56 {
                if at(f64::from(x), f64::from(y))[0] < 100 {
                    dark += 1;
                }
            }
        }
        assert!(dark > 100, "label drew {dark} dark pixels");
    }

    #[test]
    fn icons_render_from_their_svg_and_debug_draws_ids() {
        let mut icon = shape("icon", "svg", 0.0, 0.0, 64.0, 64.0);
        icon["svg"] = json!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 10 10"><rect width="10" height="10" fill="currentColor"/></svg>"#
        );
        icon["strokeColor"] = json!("#1971c2");
        icon["icon"] = json!({"id": "x", "pack": "lucide", "color": "stroke"});
        let elements = vec![icon];
        let view = choose_view(&elements, None, None, Some(1.0)).unwrap();
        let svg = board_svg(&elements, &view, &HashMap::new(), true);
        assert!(svg.contains("data-debug"));
        assert!(svg.contains(">icon</text>"));
        let png = rasterize(&svg, &view).unwrap();
        let centre = pixel(
            &png,
            (32.0 - view.bounds.x) as u32,
            (32.0 - view.bounds.y) as u32,
        );
        assert_eq!(centre, [0x19, 0x71, 0xc2, 255]);
    }

    #[test]
    fn draws_an_ellipse_arc_as_a_pie_slice() {
        let whole = shape("e", "ellipse", 0.0, 0.0, 100.0, 100.0);
        assert!(ellipse(&whole, "p").starts_with("<ellipse"));
        let mut slice = whole.clone();
        slice["startAngle"] = json!(0);
        slice["sweepAngle"] = json!(90);
        let svg = ellipse(&slice, "p");
        // Centre, out along a quarter turn clockwise (down on screen), back.
        assert!(svg.starts_with(r#"<path d="M50 50 L100 50"#), "{svg}");
        assert!(svg.contains(" Z\""));
        assert_eq!(
            ellipse_arc(&slice).map(|(s, e)| e - s),
            Some(90f64.to_radians())
        );
        slice["sweepAngle"] = json!(360);
        assert!(ellipse_arc(&slice).is_none());
        // Rough slices follow the same wedge.
        slice["sweepAngle"] = json!(90);
        slice["roughness"] = json!(1);
        assert!(rough_passes(&slice).is_some());
    }

    #[test]
    fn underlined_text_and_notes_draw_their_underline() {
        let mut text = label("t", "none", "Read me", 0.0, 0.0, 200.0);
        text["containerId"] = Value::Null;
        assert!(!text_element(&text, &HashMap::new()).contains("text-decoration"));
        text["textDecoration"] = json!("underline");
        assert!(text_element(&text, &HashMap::new()).contains(r#"text-decoration="underline""#));
        let mut sticky = text.clone();
        sticky["type"] = json!("note");
        assert!(note(&sticky, "p").contains(r#"text-decoration="underline""#));
    }

    #[test]
    fn blank_lines_keep_their_space() {
        let mut text = label("t", "none", "One\n\nThree", 0.0, 0.0, 200.0);
        text["containerId"] = Value::Null;
        let svg = text_element(&text, &HashMap::new());
        let ys: Vec<f64> = svg
            .split("<tspan")
            .skip(1)
            .map(|t| {
                let y = t.split("y=\"").nth(1).unwrap();
                y[..y.find('"').unwrap()].parse().unwrap()
            })
            .collect();
        assert_eq!(ys.len(), 2);
        assert!((ys[1] - ys[0] - 2.0 * 20.0 * fonts::LINE_HEIGHT).abs() < 1e-6);
    }

    #[test]
    fn text_offset_shifts_free_text_without_moving_bound_labels() {
        let mut text = label("t", "none", "Hello", 10.0, 20.0, 80.0);
        text["containerId"] = Value::Null;
        let base = text_element(&text, &HashMap::new());
        text["textOffsetY"] = json!(40.0);
        let shifted = text_element(&text, &HashMap::new());
        let y_of = |svg: &str| {
            let text = svg.split("<text").nth(1).unwrap();
            let y = text.split("y=\"").nth(1).unwrap();
            y[..y.find('"').unwrap()].parse::<f64>().unwrap()
        };
        assert!((y_of(&shifted) - y_of(&base) - 40.0).abs() < 1e-6);

        let mut bound = label("t", "box", "Hello", 10.0, 20.0, 80.0);
        bound["textOffsetY"] = json!(40.0);
        let bound_svg = text_element(&bound, &HashMap::new());
        assert!((y_of(&bound_svg) - y_of(&base)).abs() < 1e-6);
    }

    #[test]
    fn bound_labels_wrap_at_their_container_not_their_measured_width() {
        let width = fonts::Measure::new("sans", false, 24.0).width("Try it!");
        let mut text = label("t", "box", "Try it!", 0.0, 0.0, width);
        text["fontSize"] = json!(24);
        let container = shape("box", "rectangle", 0.0, 0.0, 200.0, 80.0);
        let by_id: ById<'_> = [("box", &container)].into_iter().collect();
        assert_eq!(text_element(&text, &by_id).matches("<tspan").count(), 1);
    }

    #[test]
    fn rough_shapes_wobble_and_clean_ones_do_not() {
        let clean = shape("a", "rectangle", 0.0, 0.0, 200.0, 100.0);
        let svg = element_svg(&clean, "p", &HashMap::new(), &HashMap::new());
        assert!(svg.starts_with("<rect"));
        for kind in ["rectangle", "ellipse", "diamond"] {
            let mut rough = shape("a", kind, 0.0, 0.0, 200.0, 100.0);
            rough["roughness"] = json!(1);
            rough["seed"] = json!(42);
            let svg = element_svg(&rough, "p", &HashMap::new(), &HashMap::new());
            // Drawn round twice: a filled pass, then a stroke-only pass.
            assert_eq!(svg.matches("<path").count(), rough::PASSES, "{kind}: {svg}");
            assert_eq!(svg.matches(r#"fill="none""#).count(), 1, "{kind}: {svg}");
            // The same seed draws the same wobble.
            assert_eq!(
                svg,
                element_svg(&rough, "p", &HashMap::new(), &HashMap::new())
            );
        }
    }

    #[test]
    fn closed_freehand_keeps_its_outline_and_open_strokes_stay_open() {
        let mut stroke = shape("f", "freehand", 0.0, 0.0, 40.0, 30.0);
        let closed =
            json!([{"x": 0, "y": 0}, {"x": 40, "y": 0}, {"x": 40, "y": 30}, {"x": 0, "y": 0}]);
        stroke["points"] = closed;
        let svg = freehand(&stroke, "p");
        assert!(
            svg.contains("<polygon") && svg.contains("<polyline"),
            "{svg}"
        );

        stroke["points"] = json!([{"x": 0, "y": 0}, {"x": 40, "y": 0}, {"x": 40, "y": 30}]);
        let svg = freehand(&stroke, "p");
        assert!(
            !svg.contains("<polygon") && svg.contains("<polyline"),
            "{svg}"
        );

        // A bucket-fill region is fill only.
        stroke["fillParentId"] = json!("box");
        let svg = freehand(&stroke, "p");
        assert!(
            svg.contains("<polygon") && !svg.contains("<polyline"),
            "{svg}"
        );
    }

    #[test]
    fn triangle_arrowheads_are_filled() {
        let mut a = arrow("a", (0.0, 0.0), (100.0, 0.0));
        a["endArrowhead"] = json!("triangle");
        let svg = linear(&a);
        assert!(svg.contains(r##"Z" fill="#1c1917""##), "{svg}");
    }

    #[test]
    fn frame_contents_are_clipped_but_arrows_leaving_the_frame_are_not() {
        let mut frame = shape("f", "frame", 0.0, 0.0, 200.0, 200.0);
        frame["name"] = json!("Slide");
        let mut inside = shape("in", "rectangle", 150.0, 20.0, 100.0, 40.0);
        inside["frameId"] = json!("f");
        let outside = shape("out", "rectangle", 400.0, 20.0, 100.0, 40.0);
        let mut leaving = arrow("leaving", (180.0, 40.0), (400.0, 40.0));
        leaving["frameId"] = json!("f");
        leaving["startBinding"] = json!({"elementId": "in", "focus": 0.5});
        leaving["endBinding"] = json!({"elementId": "out", "focus": 0.5});
        let elements = vec![frame, inside, outside, leaving];
        let view = choose_view(&elements, None, None, Some(1.0)).unwrap();
        let svg = board_svg(&elements, &view, &HashMap::new(), false);
        assert_eq!(svg.matches(r#"<clipPath id="frame-clip-f">"#).count(), 1);
        assert_eq!(svg.matches(r#"clip-path="url(#frame-clip-f)""#).count(), 1);
        assert!(rasterize(&svg, &view).is_ok());
    }

    #[test]
    fn a_label_on_an_arrow_leaving_its_frame_is_not_clipped() {
        let mut frame = shape("f", "frame", 0.0, 0.0, 200.0, 200.0);
        frame["name"] = json!("Clients");
        let mut inside = shape("in", "rectangle", 50.0, 20.0, 100.0, 40.0);
        inside["frameId"] = json!("f");
        let outside = shape("out", "rectangle", 400.0, 20.0, 100.0, 40.0);
        let mut leaving = arrow("leaving", (150.0, 40.0), (400.0, 40.0));
        leaving["frameId"] = json!("f");
        leaving["startBinding"] = json!({"elementId": "in", "focus": 0.5});
        leaving["endBinding"] = json!({"elementId": "out", "focus": 0.5});
        // The label sits in the gap, outside the frame, but carries its id.
        let mut tag = label("tag", "leaving", "HTTPS", 250.0, 30.0, 80.0);
        tag["frameId"] = json!("f");
        let mut kept = label("kept", "in", "Inside", 60.0, 30.0, 80.0);
        kept["frameId"] = json!("f");
        let elements = vec![frame, inside, outside, leaving, tag, kept];
        let view = choose_view(&elements, None, None, Some(1.0)).unwrap();
        let svg = board_svg(&elements, &view, &HashMap::new(), false);
        // Only the rectangle inside and its own label are clipped; the
        // arrow and its label are drawn whole.
        assert_eq!(svg.matches(r#"clip-path="url(#frame-clip-f)""#).count(), 2);
        let https = svg.lines().find(|line| line.contains(">HTTPS<"));
        assert!(
            https.is_some_and(|line| !line.contains("clip-path")),
            "{svg}"
        );
        assert!(rasterize(&svg, &view).is_ok());
    }

    #[test]
    fn hostile_text_is_escaped() {
        let elements = vec![label(
            "t",
            "x",
            "</text><script>alert(1)</script> & \u{1}",
            0.0,
            0.0,
            300.0,
        )];
        let view = choose_view(&elements, None, None, Some(1.0)).unwrap();
        let svg = board_svg(&elements, &view, &HashMap::new(), false);
        assert!(!svg.contains("<script>"));
        assert!(rasterize(&svg, &view).is_ok());
    }
}
