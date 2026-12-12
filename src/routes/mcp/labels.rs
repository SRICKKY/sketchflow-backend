//! Labels and icons that belong to a shape or connector.
//!
//! A label is a text element bound to its container with `containerId`, the
//! way the editor binds text it creates: the editor lays it out inside the
//! container and moves it whenever the container moves. Layout here mirrors
//! `layoutBoundText` (`geometry/boundText.ts`) so a label lands where the
//! editor would put it. A shape's icon is an icon element grouped with the
//! shape, so selecting, moving or deleting the shape in the editor takes the
//! icon along.

use serde_json::{json, Map, Value};

use super::{fonts, routing::Rect};

/// The editor's `BOUND_TEXT_PADDING`.
pub(super) const PADDING: f64 = 16.0;
/// The editor's `ARROW_LABEL_MAX_WIDTH`.
const ARROW_LABEL_MAX_WIDTH: f64 = 320.0;
/// The editor's `ICON_LABEL_GAP`.
const ICON_LABEL_GAP: f64 = 8.0;
/// Space between a shape's icon and its label.
pub(super) const ICON_GAP: f64 = 6.0;
pub(super) const DEFAULT_LABEL_SIZE: f64 = 16.0;
pub(super) const DEFAULT_MIN_LABEL_SIZE: f64 = 10.0;
pub(super) const DEFAULT_CONNECTOR_LABEL_SIZE: f64 = 16.0;
/// Background behind connector labels so the line does not run through them.
pub(super) const CONNECTOR_LABEL_BACKGROUND: &str = "#ffffff";
pub(super) const MAX_LABEL_CHARS: usize = 2000;

fn number(element: &Value, key: &str) -> f64 {
    element[key]
        .as_f64()
        .filter(|n| n.is_finite())
        .unwrap_or(0.0)
}

pub(super) fn rect_of(element: &Value) -> Rect {
    Rect {
        x: number(element, "x"),
        y: number(element, "y"),
        width: number(element, "width"),
        height: number(element, "height"),
    }
}

pub(super) fn is_shape(element: &Value) -> bool {
    matches!(
        element["type"].as_str(),
        Some("rectangle" | "ellipse" | "diamond")
    )
}

/// Whether the editor binds labels to this kind of element.
pub(super) fn is_label_container(element: &Value) -> bool {
    is_shape(element) || element["type"] == "arrow" || element["type"] == "svg"
}

/// The editor's `getBoundTextMaxWidth`.
pub(super) fn max_width(container: &Value) -> f64 {
    let width = number(container, "width");
    match container["type"].as_str() {
        Some("arrow") => ARROW_LABEL_MAX_WIDTH,
        Some("svg") => (width * 2.5).round().max(160.0),
        Some("ellipse") => {
            ((width / 2.0 * std::f64::consts::SQRT_2).round() - PADDING * 2.0).max(24.0)
        }
        Some("diamond") => ((width / 2.0).round() - PADDING * 2.0).max(24.0),
        _ => (width - PADDING * 2.0).max(24.0),
    }
}

/// The editor's `getBoundTextMaxHeight`.
pub(super) fn max_height(container: &Value) -> f64 {
    let height = number(container, "height");
    match container["type"].as_str() {
        Some("arrow" | "svg") => f64::INFINITY,
        Some("ellipse") => {
            ((height / 2.0 * std::f64::consts::SQRT_2).round() - PADDING * 2.0).max(24.0)
        }
        Some("diamond") => ((height / 2.0).round() - PADDING * 2.0).max(24.0),
        _ => (height - PADDING * 2.0).max(24.0),
    }
}

/// The shape size whose label area is `width` x `height`: the inverse of
/// [`max_width`] and [`max_height`].
fn shape_size_for(kind: &str, width: f64, height: f64) -> (f64, f64) {
    let grow = |inner: f64| match kind {
        "ellipse" => ((inner + PADDING * 2.0) * std::f64::consts::SQRT_2).ceil(),
        "diamond" => ((inner + PADDING * 2.0) * 2.0).ceil(),
        _ => (inner + PADDING * 2.0).ceil(),
    };
    (grow(width), grow(height))
}

/// The editor's `contentBox`: the label area, centred in the shape.
pub(super) fn content_box(container: &Value) -> Rect {
    let (width, height) = (max_width(container), max_height(container));
    Rect {
        x: number(container, "x") + (number(container, "width") - width) / 2.0,
        y: number(container, "y") + (number(container, "height") - height) / 2.0,
        width,
        height,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum IconPosition {
    Top,
    Left,
    Center,
}

impl IconPosition {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Top => "top",
            Self::Left => "left",
            Self::Center => "center",
        }
    }
}

/// The icon size used when none is given: about a third of the shape.
pub(super) fn default_icon_size(width: f64, height: f64) -> f64 {
    (width.min(height) * 0.35).clamp(20.0, 40.0).round()
}

/// How a label should be drawn.
#[derive(Debug, Clone)]
pub(super) struct LabelStyle {
    pub family: String,
    pub bold: bool,
    pub italic: bool,
    pub align: String,
    pub color: String,
    /// Largest size, used when it fits.
    pub max_size: f64,
    /// Smallest size the label may shrink to.
    pub min_size: f64,
}

/// A label fitted to its shape.
#[derive(Debug, Clone)]
pub(super) struct Fitted {
    pub text: String,
    pub size: f64,
    /// True when even the smallest size does not fit.
    pub overflow: bool,
}

/// The room a label has inside a shape once its icon is placed, as a wrap
/// width and a height.
fn label_room(shape: &Value, icon: Option<(IconPosition, f64)>) -> (f64, f64) {
    let (width, height) = (max_width(shape), max_height(shape));
    match icon {
        Some((IconPosition::Top, size)) => (width, height - size - ICON_GAP),
        Some((IconPosition::Left, size)) => (width - (size + ICON_GAP) * 2.0, height),
        _ => (width, height),
    }
}

/// Fits `text` into the shape: the largest size from `max_size` down to
/// `min_size` whose wrapped lines fit. With `auto_size`, the label keeps
/// `max_size` and the shape grows (down and to the right) to hold it.
/// Labels beside a left icon get hard line breaks, so the editor's own
/// layout, which centres the label in the whole shape, cannot run it into
/// the icon.
pub(super) fn fit(
    shape: &mut Map<String, Value>,
    text: &str,
    style: &LabelStyle,
    icon: Option<(IconPosition, f64)>,
    auto_size: bool,
) -> Fitted {
    let kind = shape
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or("rectangle")
        .to_owned();
    let lay = |size: f64, wrap: f64| {
        fonts::layout(text, &style.family, style.bold, size, Some(wrap.max(1.0)))
    };
    let finish = |size: f64, wrap: f64, overflow: bool| {
        let text = if matches!(icon, Some((IconPosition::Left, _))) {
            lay(size, wrap).lines.join("\n")
        } else {
            text.to_owned()
        };
        Fitted {
            text,
            size,
            overflow,
        }
    };

    if auto_size {
        let size = style.max_size;
        let current = Value::Object(shape.clone());
        let (wrap, _) = label_room(&current, icon);
        let layout = lay(size, wrap);
        // A single word wider than the room widens the shape.
        let extra_width = (layout.width - wrap).max(0.0);
        let icon_h = match icon {
            Some((IconPosition::Top, s)) => s + ICON_GAP,
            _ => 0.0,
        };
        let (need_w, need_h) = shape_size_for(
            &kind,
            max_width(&current) + extra_width,
            layout.height + icon_h,
        );
        let width = number(&current, "width").max(need_w);
        let height = number(&current, "height").max(need_h);
        shape.insert("width".into(), json!(width));
        shape.insert("height".into(), json!(height));
        let (wrap, _) = label_room(&Value::Object(shape.clone()), icon);
        return finish(size, wrap, false);
    }

    let current = Value::Object(shape.clone());
    let (wrap, room) = label_room(&current, icon);
    let mut size = style.max_size;
    loop {
        let layout = lay(size, wrap);
        if layout.height <= room + 0.5 && layout.width <= wrap + 0.5 {
            return finish(size, wrap, false);
        }
        if size <= style.min_size {
            return finish(style.min_size, wrap, true);
        }
        size = (size - 1.0).max(style.min_size);
    }
}

/// The text element for a shape label, before it is given an ID.
pub(super) fn shape_label(
    shape: &Value,
    fitted: &Fitted,
    style: &LabelStyle,
    icon: Option<IconPosition>,
    z_index: i64,
) -> Map<String, Value> {
    let mut label = super::base_element("text", 0.0, 0.0, 10.0, 10.0, z_index);
    label.insert("text".into(), json!(fitted.text));
    label.insert("fontSize".into(), json!(fitted.size));
    label.insert("fontFamily".into(), json!(style.family));
    label.insert(
        "fontWeight".into(),
        json!(if style.bold { "bold" } else { "normal" }),
    );
    label.insert(
        "fontStyle".into(),
        json!(if style.italic { "italic" } else { "normal" }),
    );
    label.insert("textAlign".into(), json!(style.align));
    label.insert("strokeColor".into(), json!(style.color));
    // Under a top icon the label sits at the bottom of the shape.
    let align = if icon == Some(IconPosition::Top) {
        "bottom"
    } else {
        "middle"
    };
    label.insert("verticalAlign".into(), json!(align));
    label.insert("containerId".into(), shape["id"].clone());
    layout_bound_text(shape, &mut label, None);
    label
}

/// Where a shape's icon goes. With a top icon the icon is centred in the
/// space above the label.
pub(super) fn icon_origin(
    shape: &Value,
    position: IconPosition,
    size: f64,
    label: Option<&Map<String, Value>>,
) -> (f64, f64) {
    let (x, y) = (number(shape, "x"), number(shape, "y"));
    let (w, h) = (number(shape, "width"), number(shape, "height"));
    let content = content_box(shape);
    match (position, label) {
        (IconPosition::Top, Some(label)) => {
            let label_top = label["y"].as_f64().unwrap_or(content.bottom());
            let space = (label_top - ICON_GAP - content.y).max(size);
            (x + (w - size) / 2.0, content.y + (space - size) / 2.0)
        }
        (IconPosition::Left, _) => (content.x, y + (h - size) / 2.0),
        _ => (x + (w - size) / 2.0, y + (h - size) / 2.0),
    }
}

/// Positions and sizes bound text inside its container, as the editor's
/// `layoutBoundText`. `anchor` overrides where a connector label sits.
pub(super) fn layout_bound_text(
    container: &Value,
    text: &mut Map<String, Value>,
    anchor: Option<(f64, f64)>,
) {
    let value = Value::Object(text.clone());
    let family = value["fontFamily"].as_str().unwrap_or("sans").to_owned();
    let bold = value["fontWeight"] == "bold";
    let size = value["fontSize"]
        .as_f64()
        .filter(|s| *s > 0.0)
        .unwrap_or(20.0);
    let content = value["text"].as_str().unwrap_or("").to_owned();
    let max_w = max_width(container);
    let layout = fonts::layout(&content, &family, bold, size, Some(max_w));
    // A pixel of slack: the editor wraps bound text at its stored width,
    // and the exact measured width breaks lines on rounding.
    let width = (layout.width.ceil() + 1.0).min(max_w);
    let min_height = size * fonts::LINE_HEIGHT;
    let (x, y, height) = match container["type"].as_str() {
        Some("arrow") => {
            let points = arrow_points(container);
            let (ax, ay) = anchor.unwrap_or_else(|| super::routing::label_anchor(&points));
            let height = layout.height.max(min_height);
            text.insert("autoResize".into(), json!(true));
            text.insert("rotation".into(), json!(0));
            (ax - width / 2.0, ay - height / 2.0, height)
        }
        Some("svg") => {
            let height = layout.height.max(min_height);
            text.insert("autoResize".into(), json!(true));
            text.insert("rotation".into(), json!(0));
            text.insert("textAlign".into(), json!("center"));
            text.insert("verticalAlign".into(), json!("top"));
            (
                number(container, "x") + number(container, "width") / 2.0 - width / 2.0,
                number(container, "y") + number(container, "height") + ICON_LABEL_GAP,
                height,
            )
        }
        _ => {
            let height = layout.height.max(min_height).min(max_height(container));
            let content_box = content_box(container);
            let y = match value["verticalAlign"].as_str().unwrap_or("middle") {
                "top" => content_box.y,
                "bottom" => content_box.bottom() - height,
                _ => content_box.y + (content_box.height - height) / 2.0,
            };
            text.insert("rotation".into(), container["rotation"].clone());
            (content_box.x + (content_box.width - width) / 2.0, y, height)
        }
    };
    text.insert("x".into(), json!(x));
    text.insert("y".into(), json!(y));
    text.insert("width".into(), json!(width));
    text.insert("height".into(), json!(height));
    if !container["frameId"].is_null() {
        text.insert("frameId".into(), container["frameId"].clone());
    }
}

/// An arrow's points in world coordinates.
pub(super) fn arrow_points(arrow: &Value) -> Vec<(f64, f64)> {
    let (x, y) = (number(arrow, "x"), number(arrow, "y"));
    arrow["points"]
        .as_array()
        .map(|points| {
            points
                .iter()
                .map(|p| (x + number(p, "x"), y + number(p, "y")))
                .collect()
        })
        .unwrap_or_default()
}

/// The label bound to a container, if any.
pub(super) fn bound_label<'a>(board: &'a [Value], container_id: &str) -> Option<&'a Value> {
    board
        .iter()
        .find(|e| e["type"] == "text" && e["containerId"].as_str() == Some(container_id))
}

/// The icon placed in a shape: an icon in the shape's group whose centre is
/// inside the shape.
pub(super) fn shape_icon<'a>(board: &'a [Value], shape: &Value) -> Option<&'a Value> {
    let group = shape["groupId"].as_str().filter(|g| !g.is_empty())?;
    let area = rect_of(shape);
    board.iter().find(|e| {
        e["type"] == "svg"
            && e["groupId"].as_str() == Some(group)
            && e["containerId"].is_null()
            && {
                let (cx, cy) = rect_of(e).center();
                cx > area.x && cx < area.right() && cy > area.y && cy < area.bottom()
            }
    })
}

/// Which way an existing icon sits in its shape.
pub(super) fn infer_icon_position(shape: &Value, icon: &Value, has_label: bool) -> IconPosition {
    let (sx, _) = rect_of(shape).center();
    let (ix, _) = rect_of(icon).center();
    if (ix - sx).abs() > 2.0 {
        IconPosition::Left
    } else if has_label {
        IconPosition::Top
    } else {
        IconPosition::Center
    }
}

/// The group that ties a new shape to its icon. Stable per shape, so a
/// retried batch writes the same group.
pub(super) fn icon_group_id(shape_id: &str) -> String {
    format!("{shape_id}_icon")
}

/// The board as an agent reads it: each bound label becomes a `label` field
/// on its container, and each shape's icon an `icon` field on the shape,
/// instead of separate elements. Order is kept for everything else.
pub(super) fn fold(board: &[Value]) -> Vec<Value> {
    use std::collections::{HashMap, HashSet};
    let ids: HashSet<&str> = board.iter().filter_map(|e| e["id"].as_str()).collect();
    let mut labels: HashMap<&str, &Value> = HashMap::new();
    for element in board {
        if element["type"] != "text" {
            continue;
        }
        if let Some(container) = element["containerId"].as_str().filter(|c| ids.contains(c)) {
            labels.entry(container).or_insert(element);
        }
    }
    let mut icons: HashMap<&str, &Value> = HashMap::new();
    let mut folded: HashSet<&str> = labels.values().filter_map(|l| l["id"].as_str()).collect();
    for shape in board.iter().filter(|e| is_shape(e)) {
        let Some(icon) = shape_icon(board, shape) else {
            continue;
        };
        let (Some(shape_id), Some(icon_id)) = (shape["id"].as_str(), icon["id"].as_str()) else {
            continue;
        };
        // An icon with its own label stays a separate element.
        if labels.contains_key(icon_id) || folded.contains(icon_id) {
            continue;
        }
        folded.insert(icon_id);
        icons.insert(shape_id, icon);
    }
    board
        .iter()
        .filter(|e| !e["id"].as_str().is_some_and(|id| folded.contains(id)))
        .map(|element| {
            let Some(id) = element["id"].as_str() else {
                return element.clone();
            };
            let mut element = element.clone();
            if let Some(label) = labels.get(id) {
                element["label"] = json!({
                    "id": label["id"],
                    "text": label["text"],
                    "fontSize": label["fontSize"],
                    "fontFamily": label["fontFamily"],
                    "fontWeight": label["fontWeight"],
                    "textAlign": label["textAlign"],
                    "color": label["strokeColor"],
                });
            }
            if let Some(icon) = icons.get(id) {
                let has_label = labels.contains_key(id);
                element["icon"] = json!({
                    "id": icon["id"],
                    "iconId": icon["icon"]["id"],
                    "position": infer_icon_position(&element, icon, has_label).as_str(),
                    "size": number(icon, "width"),
                });
            }
            element
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn shape(kind: &str, w: f64, h: f64) -> Map<String, Value> {
        let mut shape = super::super::base_element(kind, 100.0, 100.0, w, h, 1);
        shape.insert("id".into(), json!("s"));
        shape
    }

    fn style(max: f64) -> LabelStyle {
        LabelStyle {
            family: "sans".into(),
            bold: false,
            italic: false,
            align: "center".into(),
            color: "#1c1917".into(),
            max_size: max,
            min_size: 10.0,
        }
    }

    fn lines(label: &Map<String, Value>) -> usize {
        let value = Value::Object(label.clone());
        let width = value["width"].as_f64().unwrap();
        fonts::layout(
            value["text"].as_str().unwrap(),
            "sans",
            false,
            value["fontSize"].as_f64().unwrap(),
            Some(width.max(max_width(&value)) + 0.5),
        )
        .lines
        .len()
    }

    #[test]
    fn a_short_label_keeps_its_size_and_is_centred() {
        let mut box_ = shape("rectangle", 180.0, 90.0);
        let fitted = fit(&mut box_, "Regional Kafka", &style(16.0), None, false);
        assert_eq!((fitted.size, fitted.overflow), (16.0, false));
        let shape = Value::Object(box_);
        let label = shape_label(&shape, &fitted, &style(16.0), None, 2);
        let (lx, ly) = (label["x"].as_f64().unwrap(), label["y"].as_f64().unwrap());
        let (lw, lh) = (
            label["width"].as_f64().unwrap(),
            label["height"].as_f64().unwrap(),
        );
        assert!((lx + lw / 2.0 - 190.0).abs() < 0.01, "centred across");
        assert!((ly + lh / 2.0 - 145.0).abs() < 0.01, "centred down");
        assert_eq!(label["containerId"], "s");
    }

    #[test]
    fn long_labels_wrap_then_shrink_to_fit() {
        let text = "Aggregation service that rolls clicks up per minute per advertiser";
        let mut box_ = shape("rectangle", 180.0, 90.0);
        let fitted = fit(&mut box_, text, &style(16.0), None, false);
        assert!(fitted.size < 16.0 && fitted.size >= 10.0, "{}", fitted.size);
        assert!(!fitted.overflow);
        let layout = fonts::layout(text, "sans", false, fitted.size, Some(148.0));
        assert!(layout.lines.len() >= 2);
        assert!(layout.height <= 58.5);

        let mut tiny = shape("rectangle", 80.0, 40.0);
        let fitted = fit(&mut tiny, text, &style(16.0), None, false);
        assert!(fitted.overflow);
        assert_eq!(fitted.size, 10.0);
    }

    #[test]
    fn auto_size_grows_the_shape_instead_of_shrinking_text() {
        let text = "Aggregation service that rolls clicks up per minute per advertiser";
        let mut box_ = shape("rectangle", 180.0, 60.0);
        let fitted = fit(&mut box_, text, &style(16.0), None, true);
        assert_eq!((fitted.size, fitted.overflow), (16.0, false));
        let shape = Value::Object(box_);
        assert_eq!(shape["width"], json!(180.0));
        let needed = fonts::layout(text, "sans", false, 16.0, Some(148.0)).height;
        assert!(
            max_height(&shape) >= needed,
            "{} < {needed}",
            max_height(&shape)
        );
    }

    #[test]
    fn left_icons_get_room_and_hard_breaks() {
        let mut box_ = shape("rectangle", 220.0, 80.0);
        let fitted = fit(
            &mut box_,
            "Click ingestion gateway",
            &style(16.0),
            Some((IconPosition::Left, 32.0)),
            false,
        );
        let shape = Value::Object(box_);
        let label = shape_label(&shape, &fitted, &style(16.0), Some(IconPosition::Left), 2);
        let (ix, _) = icon_origin(&shape, IconPosition::Left, 32.0, Some(&label));
        assert_eq!(ix, 116.0);
        assert!(
            label["x"].as_f64().unwrap() >= ix + 32.0 + ICON_GAP - 0.5,
            "{label:?}"
        );
        assert!(lines(&label) >= 1);
    }

    #[test]
    fn top_icons_sit_above_a_bottom_aligned_label() {
        let mut box_ = shape("rectangle", 180.0, 100.0);
        let fitted = fit(
            &mut box_,
            "Redis",
            &style(16.0),
            Some((IconPosition::Top, 28.0)),
            false,
        );
        let shape = Value::Object(box_);
        let label = shape_label(&shape, &fitted, &style(16.0), Some(IconPosition::Top), 2);
        assert_eq!(label["verticalAlign"], "bottom");
        let (_, iy) = icon_origin(&shape, IconPosition::Top, 28.0, Some(&label));
        assert!(iy >= 116.0 && iy + 28.0 + ICON_GAP <= label["y"].as_f64().unwrap() + 0.01);
    }

    #[test]
    fn ellipse_and_diamond_labels_use_the_inner_area() {
        let ellipse = Value::Object(shape("ellipse", 200.0, 100.0));
        let diamond = Value::Object(shape("diamond", 200.0, 100.0));
        assert_eq!(max_width(&ellipse), 109.0);
        assert_eq!(max_width(&diamond), 68.0);
        assert_eq!(shape_size_for("diamond", 68.0, 18.0), (200.0, 100.0));
    }

    #[test]
    fn fold_moves_labels_and_icons_onto_their_shape() {
        let board = vec![
            json!({"id": "s", "type": "rectangle", "x": 0.0, "y": 0.0, "width": 200.0, "height": 100.0, "groupId": "s_icon"}),
            json!({"id": "i", "type": "svg", "icon": {"id": "generic/database"}, "x": 84.0, "y": 10.0, "width": 32.0, "height": 32.0, "groupId": "s_icon"}),
            json!({"id": "t", "type": "text", "containerId": "s", "text": "API", "fontSize": 16.0, "strokeColor": "#111111"}),
            json!({"id": "loose", "type": "text", "text": "note"}),
            json!({"id": "orphan", "type": "text", "containerId": "gone", "text": "x"}),
        ];
        let folded = fold(&board);
        let ids: Vec<_> = folded.iter().map(|e| e["id"].as_str().unwrap()).collect();
        assert_eq!(ids, ["s", "loose", "orphan"]);
        assert_eq!(folded[0]["label"]["text"], "API");
        assert_eq!(folded[0]["label"]["id"], "t");
        assert_eq!(folded[0]["label"]["color"], "#111111");
        assert_eq!(folded[0]["icon"]["iconId"], "generic/database");
        assert_eq!(folded[0]["icon"]["position"], "top");
        assert_eq!(folded[0]["icon"]["size"], 32.0);
    }
}
