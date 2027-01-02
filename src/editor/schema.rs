//! Server-side port of the Next.js zod schemas in `@/lib/validation`
//! (`elementSchema`, `presentationConfigSchema`). Like zod's default object
//! parsing, accepted values are returned with unknown keys stripped.

use serde_json::{Map, Value};

use crate::error::AppError;

pub const EMBED_URL_MAX: usize = 2048;
/// Longest element `link`: a web address or `#element=<id>`.
pub const ELEMENT_LINK_MAX: usize = 2048;
/// An internal link to another element on the same board.
pub const ELEMENT_LINK_PREFIX: &str = "#element=";
const MERMAID_SOURCE_MAX: usize = 200_000;
/// Characters in a code block, as in the UI's `CODE_TEXT_MAX`.
pub const CODE_TEXT_MAX: usize = 50_000;
/// Languages a code block can be coloured as; the UI's `CODE_LANGUAGES`.
pub const CODE_LANGUAGES: &[&str] = &[
    "plain",
    "javascript",
    "typescript",
    "json",
    "python",
    "sql",
    "bash",
    "yaml",
    "rust",
    "go",
    "java",
    "html",
    "css",
];
const CODE_THEMES: &[&str] = &["dark", "light"];
/// A table's limits, as in the UI's `TABLE_MAX_ROWS`...
pub const TABLE_MAX_ROWS: usize = 100;
pub const TABLE_MAX_COLUMNS: usize = 20;
pub const TABLE_CELL_MAX: usize = 2_000;
/// Limits for an icon's library details (`IconRef` in the UI).
pub const ICON_ID_MAX: usize = 120;
pub const ICON_PACK_MAX: usize = 40;
pub const SVG_ELEMENT_FREE_MAX: usize = 250_000;
pub const SVG_ELEMENT_PRO_MAX: usize = 1_000_000;
#[cfg(test)]
const SVG_ELEMENT_MAX: usize = SVG_ELEMENT_PRO_MAX;

const FILL_STYLES: &[&str] = &["solid", "hachure", "cross-hatch", "none"];
const STROKE_STYLES: &[&str] = &["solid", "dashed", "dotted"];
const ROUNDNESS: &[&str] = &["sharp", "round", "soft"];
const ARROWHEADS: &[&str] = &["none", "arrow", "triangle", "dot"];
const ARROW_TYPES: &[&str] = &["sharp", "round", "elbow"];
const ROUTING: &[&str] = &["straight", "elbow"];
const BINDING_SIDES: &[&str] = &["n", "s", "e", "w", "center"];
const FONT_FAMILIES: &[&str] = &[
    "sans", "serif", "mono", "sketch", "display", "script", "heading",
];
const FONT_WEIGHTS: &[&str] = &["normal", "bold"];
const FONT_STYLES: &[&str] = &["normal", "italic"];
const TEXT_DECORATIONS: &[&str] = &["none", "underline"];
const TEXT_ALIGN: &[&str] = &["left", "center", "right"];
const VERTICAL_ALIGN: &[&str] = &["top", "middle", "bottom"];

type Check<T> = Result<T, String>;

/// zod `.max()`/`.min()` count UTF-16 code units, not bytes or scalar values.
fn js_len(value: &str) -> usize {
    value.encode_utf16().count()
}

fn is_int(value: f64) -> bool {
    value.fract() == 0.0
}

/// Field-by-field reader that copies only declared keys into `out`.
struct Obj<'a> {
    src: &'a Map<String, Value>,
    out: Map<String, Value>,
    path: String,
}

impl<'a> Obj<'a> {
    fn new(value: &'a Value, path: impl Into<String>) -> Check<Self> {
        let path = path.into();
        let src = value
            .as_object()
            .ok_or_else(|| format!("{path} must be an object"))?;
        Ok(Self {
            src,
            out: Map::new(),
            path,
        })
    }

    fn at(&self, key: &str) -> String {
        format!("{}.{key}", self.path)
    }

    /// Returns `None` when absent; `Some(Null)` is surfaced for nullable callers.
    fn field(&self, key: &str, required: bool) -> Check<Option<&'a Value>> {
        match self.src.get(key) {
            None if required => Err(format!("{} is required", self.at(key))),
            None => Ok(None),
            Some(value) => Ok(Some(value)),
        }
    }

    fn number(
        &mut self,
        key: &str,
        required: bool,
        rule: fn(f64) -> bool,
        desc: &str,
    ) -> Check<()> {
        if let Some(value) = self.field(key, required)? {
            let number = value
                .as_f64()
                .filter(|n| n.is_finite())
                .ok_or_else(|| format!("{} must be a finite number", self.at(key)))?;
            if !rule(number) {
                return Err(format!("{} {desc}", self.at(key)));
            }
            self.out.insert(key.into(), value.clone());
        }
        Ok(())
    }

    fn finite(&mut self, key: &str) -> Check<()> {
        self.number(key, true, |_| true, "")
    }

    fn string(&mut self, key: &str, required: bool, min: usize, max: Option<usize>) -> Check<()> {
        if let Some(value) = self.field(key, required)? {
            let text = value
                .as_str()
                .ok_or_else(|| format!("{} must be a string", self.at(key)))?;
            let len = js_len(text);
            if len < min || max.is_some_and(|max| len > max) {
                return Err(format!("{} has an invalid length", self.at(key)));
            }
            self.out.insert(key.into(), value.clone());
        }
        Ok(())
    }

    /// `z.string().min(min).nullable()` (+ `.optional()` when not required).
    fn nullable_string(&mut self, key: &str, required: bool, min: usize) -> Check<()> {
        match self.field(key, required)? {
            Some(Value::Null) => {
                self.out.insert(key.into(), Value::Null);
                Ok(())
            }
            Some(_) => self.string(key, required, min, None),
            None => Ok(()),
        }
    }

    fn one_of(&mut self, key: &str, required: bool, allowed: &[&str]) -> Check<()> {
        if let Some(value) = self.field(key, required)? {
            if !value.as_str().is_some_and(|v| allowed.contains(&v)) {
                return Err(format!(
                    "{} must be one of {}",
                    self.at(key),
                    allowed.join(", ")
                ));
            }
            self.out.insert(key.into(), value.clone());
        }
        Ok(())
    }

    fn boolean(&mut self, key: &str, required: bool) -> Check<()> {
        if let Some(value) = self.field(key, required)? {
            if !value.is_boolean() {
                return Err(format!("{} must be a boolean", self.at(key)));
            }
            self.out.insert(key.into(), value.clone());
        }
        Ok(())
    }

    fn nested(
        &mut self,
        key: &str,
        required: bool,
        nullable: bool,
        parse: fn(&Value, String) -> Check<Value>,
    ) -> Check<()> {
        match self.field(key, required)? {
            Some(Value::Null) if nullable => {
                self.out.insert(key.into(), Value::Null);
            }
            Some(value) => {
                let parsed = parse(value, self.at(key))?;
                self.out.insert(key.into(), parsed);
            }
            None => {}
        }
        Ok(())
    }

    fn points(&mut self, key: &str, min: usize) -> Check<()> {
        let value = self.field(key, true)?.unwrap();
        let items = value
            .as_array()
            .ok_or_else(|| format!("{} must be an array", self.at(key)))?;
        if items.len() < min {
            return Err(format!("{} needs at least {min} points", self.at(key)));
        }
        let mut out = Vec::with_capacity(items.len());
        for (index, item) in items.iter().enumerate() {
            out.push(point(item, format!("{}[{index}]", self.at(key)))?);
        }
        self.out.insert(key.into(), Value::Array(out));
        Ok(())
    }

    fn finish(self) -> Value {
        Value::Object(self.out)
    }

    /// A table's `columnWidths` and `cells`: one cell per column in every
    /// row, within the size limits.
    fn table(&mut self) -> Check<()> {
        let widths = self
            .field("columnWidths", true)?
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{} must be an array", self.at("columnWidths")))?;
        if widths.is_empty() || widths.len() > TABLE_MAX_COLUMNS {
            return Err(format!(
                "{} needs 1 to {TABLE_MAX_COLUMNS} columns",
                self.at("columnWidths")
            ));
        }
        if !widths
            .iter()
            .all(|w| w.as_f64().is_some_and(|w| w.is_finite() && w > 0.0))
        {
            return Err(format!(
                "{} must be positive numbers",
                self.at("columnWidths")
            ));
        }
        let rows = self
            .field("cells", true)?
            .and_then(Value::as_array)
            .ok_or_else(|| format!("{} must be an array", self.at("cells")))?;
        if rows.is_empty() || rows.len() > TABLE_MAX_ROWS {
            return Err(format!(
                "{} needs 1 to {TABLE_MAX_ROWS} rows",
                self.at("cells")
            ));
        }
        for (index, row) in rows.iter().enumerate() {
            let path = format!("{}[{index}]", self.at("cells"));
            let cells = row
                .as_array()
                .ok_or_else(|| format!("{path} must be an array"))?;
            if cells.len() != widths.len() {
                return Err(format!("{path} needs one cell per column"));
            }
            if !cells
                .iter()
                .all(|cell| cell.as_str().is_some_and(|c| js_len(c) <= TABLE_CELL_MAX))
            {
                return Err(format!(
                    "{path} cells must be text of at most {TABLE_CELL_MAX} characters"
                ));
            }
        }
        let (widths, rows) = (widths.clone(), rows.clone());
        self.out.insert("columnWidths".into(), Value::Array(widths));
        self.out.insert("cells".into(), Value::Array(rows));
        Ok(())
    }
}

fn point(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path)?;
    obj.finite("x")?;
    obj.finite("y")?;
    Ok(obj.finish())
}

fn binding(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path)?;
    obj.string("elementId", true, 1, None)?;
    obj.finite("focus")?;
    obj.one_of("side", false, BINDING_SIDES)?;
    Ok(obj.finish())
}

/// Library details of an icon drawn as an `svg` element.
fn icon_ref(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path)?;
    obj.string("id", true, 1, Some(ICON_ID_MAX))?;
    obj.string("pack", true, 1, Some(ICON_PACK_MAX))?;
    obj.one_of("color", true, &["official", "stroke"])?;
    Ok(obj.finish())
}

fn fill_clip(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path)?;
    for key in ["x", "y", "width", "height"] {
        obj.finite(key)?;
    }
    obj.one_of("roundness", false, ROUNDNESS)?;
    Ok(obj.finish())
}

fn text_fields(obj: &mut Obj<'_>) -> Check<()> {
    obj.string("text", true, 0, None)?;
    obj.number("fontSize", true, |n| n > 0.0, "must be positive")?;
    obj.one_of("fontFamily", true, FONT_FAMILIES)?;
    obj.one_of("fontWeight", true, FONT_WEIGHTS)?;
    obj.one_of("fontStyle", true, FONT_STYLES)?;
    obj.one_of("textDecoration", false, TEXT_DECORATIONS)?;
    obj.one_of("textAlign", true, TEXT_ALIGN)
}

/// Optional `pressures` of a pen stroke: one value from 0 to 1 per point.
/// A list that no longer matches the points (an edit changed them) is
/// dropped rather than refused: the stroke then simulates pressure.
fn pen_pressures(obj: &mut Obj<'_>) -> Check<()> {
    let Some(value) = obj.field("pressures", false)? else {
        return Ok(());
    };
    let items = value
        .as_array()
        .ok_or_else(|| format!("{} must be an array", obj.at("pressures")))?;
    for (index, item) in items.iter().enumerate() {
        if !item.as_f64().is_some_and(|n| (0.0..=1.0).contains(&n)) {
            return Err(format!(
                "{}[{index}] must be a number from 0 to 1",
                obj.at("pressures")
            ));
        }
    }
    let points = obj
        .out
        .get("points")
        .and_then(Value::as_array)
        .map(Vec::len);
    if points == Some(items.len()) {
        obj.out.insert("pressures".into(), value.clone());
    }
    Ok(())
}

fn fill_partition(obj: &mut Obj<'_>) -> Check<()> {
    obj.string("fillParentId", false, 1, None)?;
    obj.nested("fillClip", false, false, fill_clip)
}

/// The element id an internal link (`#element=<id>`) points at.
pub fn linked_element_id(link: &str) -> Option<&str> {
    link.strip_prefix(ELEMENT_LINK_PREFIX)
        .filter(|id| !id.is_empty() && !id.chars().any(char::is_whitespace))
}

/// Whether `link` is something the editor may open: an http(s) or mailto
/// address, or a link to an element. Anything else (`javascript:`, `data:`)
/// could run code when clicked, so it is refused.
fn is_allowed_link(link: &str) -> bool {
    if link.starts_with('#') {
        return linked_element_id(link).is_some();
    }
    url::Url::parse(link).is_ok_and(|url| match url.scheme() {
        "http" | "https" => url.host().is_some(),
        "mailto" => true,
        _ => false,
    })
}

/// Optional, nullable `link`: where clicking the element's link badge goes.
fn element_link(obj: &mut Obj<'_>) -> Check<()> {
    match obj.field("link", false)? {
        None => Ok(()),
        Some(Value::Null) => {
            obj.out.insert("link".into(), Value::Null);
            Ok(())
        }
        Some(value) => {
            let link = value
                .as_str()
                .ok_or_else(|| format!("{} must be a string", obj.at("link")))?;
            if js_len(link) > ELEMENT_LINK_MAX || !is_allowed_link(link) {
                return Err(format!(
                    "{} must be a web address or a link to an element",
                    obj.at("link")
                ));
            }
            obj.out.insert("link".into(), value.clone());
            Ok(())
        }
    }
}

fn is_note_date(value: &str) -> bool {
    let bytes = value.as_bytes();
    bytes.len() == 10
        && bytes.iter().enumerate().all(|(i, b)| match i {
            4 | 7 => *b == b'-',
            _ => b.is_ascii_digit(),
        })
}

fn validate_svg(svg: &str, path: &str) -> Check<()> {
    let document =
        roxmltree::Document::parse(svg).map_err(|_| format!("{path} must contain valid SVG"))?;
    let root = document.root_element();
    if root.tag_name().name() != "svg"
        || root.tag_name().namespace() != Some("http://www.w3.org/2000/svg")
    {
        return Err(format!("{path} must have an SVG root element"));
    }

    let mut node_count = 0;
    for node in document.descendants() {
        node_count += 1;
        if node_count > 50_000 {
            return Err(format!("{path} contains too many SVG nodes"));
        }
        if !node.is_element() {
            continue;
        }
        let tag = node.tag_name().name();
        if [
            "script",
            "foreignObject",
            "iframe",
            "object",
            "embed",
            "audio",
            "video",
        ]
        .iter()
        .any(|forbidden| tag.eq_ignore_ascii_case(forbidden))
        {
            return Err(format!("{path} contains a disallowed SVG element"));
        }
        if tag.eq_ignore_ascii_case("style") {
            let css = node.text().unwrap_or_default().to_ascii_lowercase();
            if css.contains("@import")
                || css.contains("javascript:")
                || css.contains("expression(")
                || (css.contains("url(")
                    && css
                        .split("url(")
                        .skip(1)
                        .any(|part| !part.trim_start().starts_with('#')))
            {
                return Err(format!("{path} contains unsafe SVG styles"));
            }
        }
        for attribute in node.attributes() {
            let name = attribute.name().to_ascii_lowercase();
            let value = attribute.value().trim().to_ascii_lowercase();
            if name.starts_with("on")
                || (name == "href" && !value.is_empty() && !value.starts_with('#'))
                || value.contains("javascript:")
                || value.contains("@import")
                || value.contains("expression(")
                || (value.contains("url(")
                    && value
                        .split("url(")
                        .skip(1)
                        .any(|part| !part.trim_start().starts_with('#')))
            {
                return Err(format!("{path} contains an unsafe SVG attribute"));
            }
        }
    }
    Ok(())
}

/// Validates one `SketchElement`, returning it without unknown keys.
#[cfg(test)]
pub fn element(value: &Value, path: &str) -> Check<Value> {
    element_with_svg_limit(value, path, SVG_ELEMENT_MAX)
}

pub fn svg_element_limit(is_pro: bool) -> usize {
    if is_pro {
        SVG_ELEMENT_PRO_MAX
    } else {
        SVG_ELEMENT_FREE_MAX
    }
}

pub fn contains_svg(values: &[Value]) -> bool {
    values
        .iter()
        .any(|value| value.get("type").and_then(Value::as_str) == Some("svg"))
}

/// Validates one `SketchElement` using the active account's SVG size limit.
pub fn element_with_svg_limit(value: &Value, path: &str, svg_element_max: usize) -> Check<Value> {
    let mut obj = Obj::new(value, path)?;
    let element_type = obj
        .field("type", true)?
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{path}.type must be a string"))?
        .to_owned();
    obj.out
        .insert("type".into(), Value::String(element_type.clone()));
    obj.string("id", true, 1, None)?;
    for key in ["x", "y", "width", "height", "rotation"] {
        obj.finite(key)?;
    }
    obj.string("strokeColor", true, 0, None)?;
    obj.string("backgroundColor", true, 0, None)?;
    obj.finite("strokeWidth")?;
    obj.number(
        "opacity",
        true,
        |n| (0.0..=1.0).contains(&n),
        "must be between 0 and 1",
    )?;
    obj.one_of("fillStyle", true, FILL_STYLES)?;
    obj.one_of("strokeStyle", true, STROKE_STYLES)?;
    obj.one_of("roundness", false, ROUNDNESS)?;
    obj.finite("roughness")?;
    obj.finite("seed")?;
    match obj.field("groupId", true)? {
        Some(Value::Null) => {
            obj.out.insert("groupId".into(), Value::Null);
        }
        _ => obj.string("groupId", true, 0, None)?,
    }
    obj.nullable_string("frameId", false, 1)?;
    obj.finite("zIndex")?;
    obj.boolean("locked", true)?;
    element_link(&mut obj)?;

    match element_type.as_str() {
        "rectangle" => fill_partition(&mut obj)?,
        "ellipse" => {
            // An arc (pie slice): where it starts and how far it reaches, in
            // degrees. Missing sweep draws the whole ellipse.
            obj.number("startAngle", false, |_| true, "")?;
            obj.number(
                "sweepAngle",
                false,
                |n| (1.0..=360.0).contains(&n),
                "must be between 1 and 360",
            )?;
        }
        "diamond" => {}
        "line" => {
            obj.points("points", 2)?;
            obj.nested("startBinding", false, true, binding)?;
            obj.nested("endBinding", false, true, binding)?;
        }
        "arrow" => {
            obj.points("points", 2)?;
            obj.one_of("startArrowhead", true, ARROWHEADS)?;
            obj.one_of("endArrowhead", true, ARROWHEADS)?;
            obj.one_of("arrowType", false, ARROW_TYPES)?;
            obj.nested("startBinding", true, true, binding)?;
            obj.nested("endBinding", true, true, binding)?;
            obj.one_of("routing", false, ROUTING)?;
            // Set once the user bends the arrow; moving a bound shape then
            // keeps the bend points instead of re-routing.
            obj.boolean("manualRoute", false)?;
        }
        "freehand" => {
            obj.points("points", 1)?;
            pen_pressures(&mut obj)?;
            fill_partition(&mut obj)?;
        }
        "text" => {
            text_fields(&mut obj)?;
            obj.one_of("verticalAlign", false, VERTICAL_ALIGN)?;
            obj.nullable_string("containerId", false, 1)?;
            obj.boolean("autoResize", false)?;
            // Space above the glyphs when the box is taller than the text.
            obj.number("textOffsetY", false, |n| n >= 0.0, "must be >= 0")?;
        }
        "image" => {
            obj.string("assetId", true, 1, None)?;
            obj.string("mimeType", true, 1, None)?;
            obj.number("naturalWidth", true, |n| n > 0.0, "must be positive")?;
            obj.number("naturalHeight", true, |n| n > 0.0, "must be positive")?;
        }
        "note" => {
            text_fields(&mut obj)?;
            if let Some(date) = obj.field("createdAt", false)? {
                if !date.as_str().is_some_and(is_note_date) {
                    return Err(format!("{path}.createdAt must be YYYY-MM-DD"));
                }
                obj.out.insert("createdAt".into(), date.clone());
            }
        }
        "code" => {
            obj.string("text", true, 0, Some(CODE_TEXT_MAX))?;
            obj.one_of("language", true, CODE_LANGUAGES)?;
            obj.number(
                "fontSize",
                true,
                |n| (1.0..=128.0).contains(&n),
                "must be between 1 and 128",
            )?;
            obj.one_of("codeTheme", false, CODE_THEMES)?;
        }
        "table" => {
            obj.table()?;
            obj.number(
                "fontSize",
                true,
                |n| (1.0..=128.0).contains(&n),
                "must be between 1 and 128",
            )?;
            obj.boolean("headerRow", false)?;
        }
        "frame" => obj.string("name", true, 1, Some(80))?,
        "embed" => obj.string("url", true, 0, Some(EMBED_URL_MAX))?,
        "svg" => {
            obj.string("svg", true, 1, Some(svg_element_max))?;
            if let Some(svg) = obj.field("svg", true)?.and_then(Value::as_str) {
                validate_svg(svg, &obj.at("svg"))?;
            }
            obj.string("mermaidSource", false, 0, Some(MERMAID_SOURCE_MAX))?;
            obj.one_of(
                "mermaidTheme",
                false,
                &["default", "neutral", "dark", "forest", "base"],
            )?;
            obj.nested("icon", false, false, icon_ref)?;
        }
        _ => {
            return Err(format!(
                "{path}.type is not a supported canvas element type"
            ))
        }
    }
    Ok(obj.finish())
}

pub fn elements_with_svg_limit(
    values: &[Value],
    context: &str,
    svg_element_max: usize,
) -> Result<Vec<Value>, AppError> {
    values
        .iter()
        .enumerate()
        .map(|(index, value)| {
            element_with_svg_limit(value, &format!("elements[{index}]"), svg_element_max)
        })
        .collect::<Check<Vec<_>>>()
        .map_err(|detail| AppError::BadRequest(format!("{context}: {detail}")))
}

fn frame(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path.clone())?;
    obj.string("id", true, 1, Some(100))?;
    let name = obj
        .field("name", true)?
        .and_then(Value::as_str)
        .ok_or_else(|| format!("{path}.name must be a string"))?
        .trim()
        .to_owned();
    if name.is_empty() || js_len(&name) > 80 {
        return Err(format!("{path}.name has an invalid length"));
    }
    obj.out.insert("name".into(), Value::String(name));
    obj.number(
        "order",
        true,
        |n| is_int(n) && (0.0..=100_000.0).contains(&n),
        "must be an integer from 0 to 100000",
    )?;
    obj.finite("x")?;
    obj.finite("y")?;
    for key in ["width", "height"] {
        obj.number(
            key,
            true,
            |n| n > 0.0 && n <= 1_000_000.0,
            "must be positive and at most 1000000",
        )?;
    }
    obj.string("background", false, 0, Some(64))?;
    obj.one_of("transition", false, &["none", "fade", "slide"])?;
    obj.number(
        "durationSeconds",
        false,
        |n| is_int(n) && (1.0..=86_400.0).contains(&n),
        "must be an integer from 1 to 86400",
    )?;
    obj.string("speakerNotes", false, 0, Some(10_000))?;
    // The canvas frame this slide follows.
    obj.string("elementId", false, 1, Some(100))?;
    if let Some(value) = obj.field("animations", false)? {
        let items = value
            .as_array()
            .ok_or_else(|| format!("{path}.animations must be an array"))?;
        if items.len() > 200 {
            return Err(format!("{path}.animations supports at most 200 steps"));
        }
        let parsed = items
            .iter()
            .enumerate()
            .map(|(index, item)| animation(item, format!("{path}.animations[{index}]")))
            .collect::<Check<Vec<_>>>()?;
        obj.out.insert("animations".into(), Value::Array(parsed));
    }
    Ok(obj.finish())
}

/// One build step on a slide: elements that appear together with an effect.
fn animation(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path.clone())?;
    obj.string("id", true, 1, Some(100))?;
    let ids = obj
        .field("elementIds", true)?
        .and_then(Value::as_array)
        .ok_or_else(|| format!("{path}.elementIds must be an array"))?;
    if ids.is_empty() || ids.len() > 500 {
        return Err(format!("{path}.elementIds must list 1 to 500 elements"));
    }
    if !ids.iter().all(|id| {
        id.as_str()
            .is_some_and(|id| (1..=100).contains(&js_len(id)))
    }) {
        return Err(format!("{path}.elementIds must be element ids"));
    }
    obj.out
        .insert("elementIds".into(), Value::Array(ids.clone()));
    obj.one_of(
        "effect",
        true,
        &[
            "fade-in",
            "slide-up",
            "slide-down",
            "slide-left",
            "slide-right",
        ],
    )?;
    Ok(obj.finish())
}

fn easing_curve(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path)?;
    for key in ["x1", "y1", "x2", "y2"] {
        obj.number(
            key,
            true,
            |n| (0.0..=1.0).contains(&n),
            "must be between 0 and 1",
        )?;
    }
    Ok(obj.finish())
}

fn flow(value: &Value, path: String) -> Check<Value> {
    let mut obj = Obj::new(value, path.clone())?;
    obj.one_of(
        "animation",
        false,
        &[
            "smooth-pan-zoom",
            "smart-animate",
            "linear-slide",
            "dissolve",
        ],
    )?;
    obj.one_of(
        "easing",
        false,
        &["ease-in-out", "ease-in", "ease-out", "linear", "custom"],
    )?;
    obj.nested("easingCurve", false, false, easing_curve)?;
    obj.number(
        "transitionDurationSeconds",
        false,
        |n| (0.05..=5.0).contains(&n),
        "must be between 0.05 and 5",
    )?;
    obj.number(
        "delaySeconds",
        false,
        |n| (0.0..=3.0).contains(&n),
        "must be between 0 and 3",
    )?;
    obj.one_of(
        "framingStrategy",
        false,
        &["dynamic-zoom", "fit-bounds", "center-frame"],
    )?;
    obj.boolean("parallaxDepth", false)?;
    obj.boolean("motionBlur", false)?;
    obj.one_of("motionBlurIntensity", false, &["low", "medium", "high"])?;
    obj.one_of("navigationMode", false, &["click-keys", "timed-auto"])?;
    obj.number(
        "navigationIntervalSeconds",
        false,
        |n| (1.0..=300.0).contains(&n),
        "must be between 1 and 300",
    )?;
    if obj.out.get("easing").and_then(Value::as_str) == Some("custom")
        && !obj.out.contains_key("easingCurve")
    {
        return Err(format!("{path}.easingCurve is required for custom easing"));
    }
    Ok(obj.finish())
}

/// Validates a `PresentationConfig`, returning it without unknown keys.
pub fn presentation(value: &Value) -> Result<Value, AppError> {
    let parse = || -> Check<Value> {
        let mut obj = Obj::new(value, "presentation")?;
        let frames = obj
            .field("frames", true)?
            .and_then(Value::as_array)
            .ok_or("presentation.frames must be an array")?;
        if frames.len() > 100 {
            return Err("presentation.frames supports at most 100 frames".into());
        }
        let frames = frames
            .iter()
            .enumerate()
            .map(|(index, item)| frame(item, format!("presentation.frames[{index}]")))
            .collect::<Check<Vec<_>>>()?;
        obj.out.insert("frames".into(), Value::Array(frames));
        obj.boolean("autoPlay", false)?;
        obj.nested("flow", false, false, flow)?;
        Ok(obj.finish())
    };
    parse().map_err(|detail| AppError::BadRequest(format!("Invalid presentation data: {detail}")))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn base(element_type: &str) -> Value {
        json!({
            "id": "el-1", "type": element_type, "x": 1, "y": 2.5, "width": 10, "height": 20,
            "rotation": 0, "strokeColor": "#000", "backgroundColor": "transparent",
            "strokeWidth": 2, "opacity": 1, "fillStyle": "solid", "strokeStyle": "solid",
            "roundness": "soft", "roughness": 0, "seed": 42, "groupId": null, "frameId": null,
            "zIndex": 3, "locked": false
        })
    }

    fn with(element_type: &str, extra: Value) -> Value {
        let mut value = base(element_type);
        for (key, field) in extra.as_object().unwrap() {
            value[key] = field.clone();
        }
        value
    }

    fn text_extra() -> Value {
        json!({"text":"hi","fontSize":20,"fontFamily":"sans","fontWeight":"normal","fontStyle":"normal","textAlign":"left"})
    }

    #[test]
    fn code_blocks_keep_their_language_theme_and_size() {
        let code = json!({"text":"let x = 1;\n","language":"rust","fontSize":14,"codeTheme":"light","fontFamily":"sans"});
        let parsed = element(&with("code", code.clone()), "el").unwrap();
        assert_eq!(parsed["text"], "let x = 1;\n");
        assert_eq!(parsed["language"], "rust");
        assert_eq!(parsed["fontSize"], 14);
        assert_eq!(parsed["codeTheme"], "light");
        // Text styling belongs to text elements; a code block drops it.
        assert!(parsed.get("fontFamily").is_none());
        // The theme is optional: dark.
        let mut plain = code.clone();
        plain.as_object_mut().unwrap().remove("codeTheme");
        assert!(element(&with("code", plain), "el")
            .unwrap()
            .get("codeTheme")
            .is_none());

        for (key, bad) in [
            ("language", json!("cobol")),
            ("codeTheme", json!("sepia")),
            ("fontSize", json!(0)),
            ("text", json!("x".repeat(CODE_TEXT_MAX + 1))),
        ] {
            let mut invalid = code.clone();
            invalid[key] = bad;
            assert!(element(&with("code", invalid), "el").is_err(), "{key}");
        }
    }

    #[test]
    fn tables_keep_their_cells_column_widths_and_header() {
        let table = json!({
            "cells": [["Service", "RPS"], ["API", "12 000"]],
            "columnWidths": [140, 100],
            "fontSize": 16,
            "headerRow": false,
        });
        let parsed = element(&with("table", table.clone()), "el").unwrap();
        assert_eq!(parsed["cells"], table["cells"]);
        assert_eq!(parsed["columnWidths"], table["columnWidths"]);
        assert_eq!(parsed["headerRow"], false);

        let too_many_rows: Vec<Value> = (0..=TABLE_MAX_ROWS).map(|_| json!(["a", "b"])).collect();
        for (key, bad) in [
            ("cells", json!([["a", "b"], ["c"]])),
            ("cells", json!([])),
            ("cells", Value::Array(too_many_rows)),
            ("cells", json!([["a", 1]])),
            ("cells", json!([["x".repeat(TABLE_CELL_MAX + 1), "b"]])),
            ("columnWidths", json!([140])),
            ("columnWidths", json!([140, -1])),
            ("fontSize", json!(0)),
        ] {
            let mut invalid = table.clone();
            invalid[key] = bad;
            assert!(element(&with("table", invalid), "el").is_err(), "{key}");
        }
    }

    #[test]
    fn text_and_notes_keep_an_optional_underline() {
        let mut text = text_extra();
        text["textDecoration"] = json!("underline");
        let parsed = element(&with("text", text.clone()), "el").unwrap();
        assert_eq!(parsed["textDecoration"], "underline");
        let parsed = element(&with("note", text.clone()), "el").unwrap();
        assert_eq!(parsed["textDecoration"], "underline");
        // Older boards have no textDecoration at all.
        let parsed = element(&with("text", text_extra()), "el").unwrap();
        assert!(parsed.get("textDecoration").is_none());
        text["textDecoration"] = json!("strikethrough");
        assert!(element(&with("text", text), "el").is_err());
    }

    #[test]
    fn accepts_every_sketch_element_shape() {
        let clip = json!({"x":0,"y":0,"width":5,"height":5,"roundness":"round"});
        let mut text = text_extra();
        text["verticalAlign"] = json!("middle");
        text["containerId"] = json!("box");
        text["autoResize"] = json!(false);
        text["textOffsetY"] = json!(12.0);
        let mut note = text_extra();
        note["createdAt"] = json!("2026-10-24");
        let samples = [
            with("rectangle", json!({"fillParentId":"p","fillClip":clip})),
            base("ellipse"),
            base("diamond"),
            with("line", json!({"points":[{"x":0,"y":0},{"x":1,"y":1}]})),
            with(
                "line",
                json!({"points":[{"x":0,"y":0},{"x":1,"y":1}],"startBinding":null,"endBinding":{"elementId":"box","focus":0.5,"side":"w"}}),
            ),
            with(
                "arrow",
                json!({"points":[{"x":0,"y":0},{"x":1,"y":1}],"startArrowhead":"none","endArrowhead":"arrow","arrowType":"elbow","routing":"elbow","manualRoute":true,"startBinding":{"elementId":"a","focus":0.5,"side":"n"},"endBinding":null}),
            ),
            with(
                "freehand",
                json!({"points":[{"x":0,"y":0}],"fillClip":clip}),
            ),
            with("text", text),
            with(
                "image",
                json!({"assetId":"asset","mimeType":"image/png","naturalWidth":10,"naturalHeight":10}),
            ),
            with("note", note),
            with("frame", json!({"name":"Frame 1"})),
            with("embed", json!({"url":"https://example.com"})),
            with(
                "svg",
                json!({"svg":"<svg xmlns=\"http://www.w3.org/2000/svg\" viewBox=\"0 0 10 10\"><path d=\"M0 0\"/></svg>","mermaidSource":"flowchart LR; A-->B"}),
            ),
        ];
        for sample in samples {
            let parsed = element(&sample, "el").unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(parsed, sample);
        }
    }

    #[test]
    fn keeps_pen_pressures_that_match_the_points() {
        let stroke = with(
            "freehand",
            json!({"points":[{"x":0,"y":0},{"x":4,"y":2}],"pressures":[0.25,1]}),
        );
        assert_eq!(element(&stroke, "el").unwrap(), stroke);

        let mismatched = with(
            "freehand",
            json!({"points":[{"x":0,"y":0},{"x":4,"y":2}],"pressures":[0.5]}),
        );
        let parsed = element(&mismatched, "el").unwrap();
        assert!(parsed.get("pressures").is_none());

        for bad in [json!([0.5, 1.5]), json!([0.5, "hard"]), json!("0.5")] {
            let sample = with(
                "freehand",
                json!({"points":[{"x":0,"y":0},{"x":4,"y":2}],"pressures":bad}),
            );
            assert!(element(&sample, "el").is_err(), "{bad} should be refused");
        }
    }

    #[test]
    fn accepts_every_font_family() {
        for family in ["sans", "serif", "mono", "sketch", "display", "script"] {
            for element_type in ["text", "note"] {
                let mut extra = text_extra();
                extra["fontFamily"] = json!(family);
                let sample = with(element_type, extra);
                element(&sample, "el").unwrap_or_else(|e| panic!("{family}: {e}"));
            }
        }
        let mut extra = text_extra();
        extra["fontFamily"] = json!("comic");
        assert!(element(&with("text", extra), "el").is_err());
    }

    #[test]
    fn enforces_plan_specific_svg_limits() {
        let svg = format!(
            "<svg xmlns=\"http://www.w3.org/2000/svg\"><text>{}</text></svg>",
            "x".repeat(SVG_ELEMENT_FREE_MAX + 1)
        );
        let value = with("svg", json!({"svg": svg}));

        assert!(element_with_svg_limit(&value, "el", svg_element_limit(false)).is_err());
        assert!(element_with_svg_limit(&value, "el", svg_element_limit(true)).is_ok());
    }

    #[test]
    fn keeps_icon_details_on_svg_elements() {
        let svg = r#"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><path d="M0 0h1"/></svg>"#;
        let icon = json!({"id": "k8s/pod", "pack": "kubernetes", "color": "official", "extra": 1});
        let parsed = element(&with("svg", json!({"svg": svg, "icon": icon})), "el").unwrap();
        assert_eq!(
            parsed["icon"],
            json!({"id": "k8s/pod", "pack": "kubernetes", "color": "official"})
        );

        let without = element(&with("svg", json!({"svg": svg})), "el").unwrap();
        assert!(without.get("icon").is_none());

        for bad in [
            json!({"id": "", "pack": "kubernetes", "color": "official"}),
            json!({"id": "k8s/pod", "pack": "kubernetes", "color": "pink"}),
            json!({"id": "x".repeat(ICON_ID_MAX + 1), "pack": "generic", "color": "stroke"}),
            json!(null),
        ] {
            assert!(element(&with("svg", json!({"svg": svg, "icon": bad})), "el").is_err());
        }
    }

    #[test]
    fn strips_unknown_keys_like_zod() {
        let mut value = with(
            "line",
            json!({"points":[{"x":0,"y":0,"pressure":1},{"x":1,"y":1}]}),
        );
        value["evil"] = json!("<script>");
        let parsed = element(&value, "el").unwrap();
        assert!(parsed.get("evil").is_none());
        assert!(parsed["points"][0].get("pressure").is_none());
    }

    #[test]
    fn keeps_element_links() {
        for link in [
            "https://example.com/a?b=1#c",
            "http://localhost:3000/x",
            "mailto:team@example.com",
            "#element=abc123",
        ] {
            let parsed = element(&with("rectangle", json!({ "link": link })), "el").unwrap();
            assert_eq!(parsed["link"], link);
        }
        let cleared = element(&with("text", json!({"link": null, "text": "x", "fontSize": 20, "fontFamily": "sans", "fontWeight": "normal", "fontStyle": "normal", "textAlign": "left"})), "el").unwrap();
        assert!(cleared["link"].is_null());
        assert!(element(&base("diamond"), "el")
            .unwrap()
            .get("link")
            .is_none());
    }

    #[test]
    fn refuses_links_that_could_run_code() {
        for link in [
            "javascript:alert(1)",
            "JAVASCRIPT:alert(1)",
            "data:text/html,<script>",
            "vbscript:x",
            "file:///etc/passwd",
            "#element=",
            "#element=a b",
            "#somewhere",
            "example.com",
            "https://",
            "",
        ] {
            let error = element(&with("rectangle", json!({ "link": link })), "el").unwrap_err();
            assert!(error.contains("link"), "{link}: {error}");
        }
        let long = format!("https://example.com/{}", "a".repeat(ELEMENT_LINK_MAX));
        assert!(element(&with("rectangle", json!({ "link": long })), "el").is_err());
        assert!(element(&with("rectangle", json!({ "link": 5 })), "el").is_err());
    }

    #[test]
    fn keeps_ellipse_arc_angles() {
        let parsed = element(
            &with("ellipse", json!({"startAngle": 180, "sweepAngle": 100})),
            "el",
        )
        .unwrap();
        assert_eq!(parsed["startAngle"], 180);
        assert_eq!(parsed["sweepAngle"], 100);
        let whole = element(&base("ellipse"), "el").unwrap();
        assert!(whole.get("sweepAngle").is_none());
        // Only ellipses have an arc.
        let diamond = element(&with("diamond", json!({"sweepAngle": 90})), "el").unwrap();
        assert!(diamond.get("sweepAngle").is_none());
    }

    #[test]
    fn rejects_invalid_elements() {
        let mut missing_group = base("ellipse");
        missing_group.as_object_mut().unwrap().remove("groupId");
        let invalid = [
            missing_group,
            with("ellipse", json!({"opacity": 2})),
            with("ellipse", json!({"roundness": null})),
            with("ellipse", json!({"frameId": ""})),
            with("ellipse", json!({"fillStyle": "zigzag"})),
            with("ellipse", json!({"sweepAngle": 0})),
            with("ellipse", json!({"sweepAngle": 400})),
            with("ellipse", json!({"startAngle": "north"})),
            with("line", json!({"points":[{"x":0,"y":0}]})),
            with(
                "arrow",
                json!({"points":[{"x":0,"y":0},{"x":1,"y":1}],"startArrowhead":"none","endArrowhead":"arrow","endBinding":null}),
            ),
            with(
                "text",
                json!({"text":"x","fontSize":0,"fontFamily":"sans","fontWeight":"normal","fontStyle":"normal","textAlign":"left"}),
            ),
            with(
                "image",
                json!({"assetId":"","mimeType":"image/png","naturalWidth":1,"naturalHeight":1}),
            ),
            with("note", {
                let mut n = text_extra();
                n["createdAt"] = json!("24-10-2026");
                n
            }),
            with("frame", json!({"name": "x".repeat(81)})),
            with("embed", json!({"url": "x".repeat(EMBED_URL_MAX + 1)})),
            with("svg", json!({"svg":"<svg><script>alert(1)</script></svg>"})),
            with(
                "svg",
                json!({"svg":"<svg xmlns=\"http://www.w3.org/2000/svg\" onload=\"alert(1)\"/>"}),
            ),
            with(
                "svg",
                json!({"svg":"<svg xmlns=\"http://www.w3.org/2000/svg\"><image href=\"https://example.com/x.png\"/></svg>"}),
            ),
            with("svg", json!({"svg":"x".repeat(SVG_ELEMENT_MAX + 1)})),
            with(
                "svg",
                json!({"svg":"<svg xmlns=\"http://www.w3.org/2000/svg\"/>","mermaidSource":"x".repeat(MERMAID_SOURCE_MAX + 1)}),
            ),
            base("script"),
            json!("not an object"),
        ];
        for value in invalid {
            assert!(element(&value, "el").is_err(), "{value}");
        }
    }

    #[test]
    fn validates_presentation_config() {
        let valid = json!({
            "frames":[{"id":"f","name":"  Intro ","order":0,"x":0,"y":0,"width":100,"height":50,
                "background":"#fff","transition":"fade","durationSeconds":5,"speakerNotes":"hi","elementId":"frame-1","junk":1}],
            "autoPlay": true,
            "flow": {"animation":"dissolve","easing":"custom","easingCurve":{"x1":0,"y1":0,"x2":1,"y2":1},
                "transitionDurationSeconds":0.5,"delaySeconds":0,"navigationMode":"timed-auto","navigationIntervalSeconds":3}
        });
        let parsed = presentation(&valid).unwrap();
        assert_eq!(parsed["frames"][0]["name"], "Intro");
        assert!(parsed["frames"][0].get("junk").is_none());
        assert_eq!(parsed["frames"][0]["elementId"], "frame-1");
        let animated = json!({"frames":[{"id":"f","name":"A","order":0,"x":0,"y":0,"width":1,"height":1,
            "animations":[{"id":"a1","elementIds":["e1","e2"],"effect":"slide-up","junk":true}]}]});
        let parsed = presentation(&animated).unwrap();
        assert_eq!(
            parsed["frames"][0]["animations"],
            json!([{"id":"a1","elementIds":["e1","e2"],"effect":"slide-up"}])
        );
        for invalid in [
            json!([{"id":"a","elementIds":[],"effect":"fade-in"}]),
            json!([{"id":"a","elementIds":["e"],"effect":"spin"}]),
            json!([{"id":"a","elementIds":[3],"effect":"fade-in"}]),
        ] {
            let config = json!({"frames":[{"id":"f","name":"A","order":0,"x":0,"y":0,"width":1,"height":1,"animations":invalid}]});
            assert!(presentation(&config).is_err(), "{config}");
        }
        for invalid in [
            json!({}),
            json!({"frames":[{"id":"f","name":" ","order":0,"x":0,"y":0,"width":1,"height":1}]}),
            json!({"frames":[{"id":"f","name":"a","order":1.5,"x":0,"y":0,"width":1,"height":1}]}),
            json!({"frames":[{"id":"f","name":"a","order":0,"x":0,"y":0,"width":0,"height":1}]}),
            json!({"frames":[],"flow":{"easing":"custom"}}),
            json!({"frames":[],"flow":{"delaySeconds":4}}),
        ] {
            assert!(presentation(&invalid).is_err(), "{invalid}");
        }
    }
}
