//! `apply_operations`: many drawing operations in one atomic write, with
//! temporary refs so later operations can point at elements created by
//! earlier ones. Every single-operation tool (`draw_shapes`, `add_text`,
//! `update_elements`, …) builds operations and runs them through here too,
//! so there is one code path for every write.
//!
//! Operations apply in order to an in-memory copy of the board. Nothing is
//! written until all of them succeed; then the whole batch is saved as one
//! revision. A failure names the operation's index and why it failed.

use std::collections::{BTreeMap, HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Deserializer};
use serde_json::{json, Map, Value};

use super::{
    apply_mcp_batch, apply_style, assign_mcp_identity, base_element, fit_text_box, frames, groups,
    icons, image, lenient_f64, next_z_index, routing::Side, set_optional, set_optional_string,
    validate_coordinate, validate_geometry, validate_point, ConnectorKind, ElementStyle,
    FontFamily, FontStyle, FontWeight, McpPrincipal, PointInput, ShapeKind, TextAlign, TextFont,
    UpdateElementInput, MAX_COORDINATE, MCP_WRITE_SCOPE,
};
use crate::{
    authz::BoardRole,
    editor::{
        schema::{
            CODE_LANGUAGES, CODE_TEXT_MAX, TABLE_CELL_MAX, TABLE_MAX_COLUMNS, TABLE_MAX_ROWS,
        },
        store,
    },
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

mod decorate;

use decorate::RoutePref;

/// Operations in one `apply_operations` call.
pub(super) const MAX_OPERATIONS: usize = 300;
/// Elements one batch may write (the collaboration layer's batch limit).
const MAX_BATCH_ELEMENTS: usize = 500;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ApplyOperationsInput {
    pub board_id: String,
    #[schemars(description = "The board revision you last read or wrote.")]
    pub base_revision: i64,
    #[schemars(
        description = "Unique ID for this batch (letters, digits, - and _). Retrying with the same ID never applies the batch twice."
    )]
    pub client_operation_id: String,
    #[schemars(
        description = "Operations, applied in order (1-300). Each has an \"op\" field naming its kind. Created elements can take a \"ref\" name; later operations can use that ref anywhere an element ID is accepted (connector from/to, update id, delete/group ids)."
    )]
    #[serde(deserialize_with = "operations_lenient")]
    pub ops: Vec<Operation>,
}

/// Accept the list itself or a JSON string holding it: some MCP clients
/// stringify array arguments.
fn operations_lenient<'de, D>(deserializer: D) -> Result<Vec<Operation>, D::Error>
where
    D: Deserializer<'de>,
{
    match Value::deserialize(deserializer)? {
        Value::String(text) => serde_json::from_str(&text).map_err(serde::de::Error::custom),
        value => serde_json::from_value(value).map_err(serde::de::Error::custom),
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(tag = "op", rename_all = "camelCase")]
pub(super) enum Operation {
    /// A rectangle, ellipse or diamond.
    Shape(ShapeOp),
    /// A text box.
    Text(TextOp),
    /// A block of code in a monospaced font, coloured by its language.
    Code(CodeOp),
    /// Rows and columns of text, with an optional header row.
    Table(TableOp),
    /// A data-modelling entity: a box with a bold title, a divider and a
    /// list of fields, grouped so it moves as one.
    Entity(EntityOp),
    /// A library icon (see search_icons), optionally with a label underneath.
    Icon(IconOp),
    /// A line or arrow, optionally attached to elements at either end.
    Connector(ConnectorOp),
    /// A freehand stroke through absolute points.
    Freehand(FreehandOp),
    /// A named frame. It takes in elements that lie fully inside it, and
    /// elements created later inside it join it.
    Frame(FrameOp),
    /// An image from a public URL or base64 data.
    Image(ImageOp),
    /// Change fields of an existing element (or one created earlier in this batch).
    Update(UpdateElementInput),
    /// Delete elements. Labels bound to them go too; frame children are released.
    Delete(IdsOp),
    /// Group elements. Elements already in a group bring their whole group.
    Group(IdsOp),
    /// Dissolve the groups these elements belong to.
    Ungroup(IdsOp),
}

impl Operation {
    fn name(&self) -> &'static str {
        match self {
            Self::Shape(_) => "shape",
            Self::Text(_) => "text",
            Self::Code(_) => "code",
            Self::Table(_) => "table",
            Self::Entity(_) => "entity",
            Self::Icon(_) => "icon",
            Self::Connector(_) => "connector",
            Self::Freehand(_) => "freehand",
            Self::Frame(_) => "frame",
            Self::Image(_) => "image",
            Self::Update(_) => "update",
            Self::Delete(_) => "delete",
            Self::Group(_) => "group",
            Self::Ungroup(_) => "ungroup",
        }
    }

    fn declared_ref(&self) -> Option<&str> {
        match self {
            Self::Shape(op) => op.reference.as_deref(),
            Self::Text(op) => op.reference.as_deref(),
            Self::Code(op) => op.reference.as_deref(),
            Self::Table(op) => op.reference.as_deref(),
            Self::Entity(op) => op.reference.as_deref(),
            Self::Icon(op) => op.reference.as_deref(),
            Self::Connector(op) => op.reference.as_deref(),
            Self::Freehand(op) => op.reference.as_deref(),
            Self::Frame(op) => op.reference.as_deref(),
            Self::Image(op) => op.reference.as_deref(),
            _ => None,
        }
    }
}

const REF_DESCRIPTION: &str =
    "Name for the created element, unique in this batch. Later operations can use it in place of an element ID; the result maps each ref to its element ID.";

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ShapeOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(description = "rectangle (default), ellipse or diamond.")]
    pub shape: Option<ShapeKind>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[serde(alias = "w")]
    #[schemars(description = "Width (alias w), positive.")]
    pub width: f64,
    #[serde(alias = "h")]
    #[schemars(description = "Height (alias h), positive.")]
    pub height: f64,
    pub style: Option<ElementStyle>,
    #[schemars(
        description = "Text inside the shape, centred. It wraps to the shape's width and shrinks from fontSize toward minFontSize until it fits. The label belongs to the shape: it moves, resizes and is deleted with it, and get_board returns it as the shape's label field."
    )]
    pub label: Option<String>,
    #[schemars(description = "Largest label font size, 8-200. Default 16.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub font_size: Option<f64>,
    #[schemars(description = "Smallest size the label may shrink to, 8-200. Default 10.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub min_font_size: Option<f64>,
    #[schemars(
        description = "Label font: sans (default), serif, mono, sketch, display or script."
    )]
    pub font_family: Option<FontFamily>,
    #[schemars(description = "Label weight: normal (default) or bold.")]
    pub font_weight: Option<FontWeight>,
    #[schemars(description = "Label alignment: center (default), left or right.")]
    pub text_align: Option<TextAlign>,
    #[schemars(
        description = "Hex label colour such as \"#ffffff\". Defaults to the shape's stroke colour."
    )]
    pub label_color: Option<String>,
    #[schemars(
        description = "Icon ID from search_icons to draw inside the shape. It is grouped with the shape, so it moves and is deleted with it."
    )]
    pub icon: Option<String>,
    #[schemars(
        description = "top (default with a label: icon above, label below), left (label to its right) or center (icon only, no label)."
    )]
    pub icon_position: Option<IconPositionInput>,
    #[schemars(
        description = "Icon width and height, 12-256. Default about a third of the shape's smaller side."
    )]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub icon_size: Option<f64>,
    #[schemars(
        description = "Grow the shape (down and to the right) so the label fits at fontSize, instead of shrinking the text."
    )]
    pub auto_size: Option<bool>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum IconPositionInput {
    Top,
    Left,
    Center,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum RoutingInput {
    Straight,
    Orthogonal,
    Curved,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum SideInput {
    Top,
    Right,
    Bottom,
    Left,
    Auto,
}

impl SideInput {
    pub(super) fn side(self) -> Option<Side> {
        match self {
            Self::Top => Some(Side::North),
            Self::Right => Some(Side::East),
            Self::Bottom => Some(Side::South),
            Self::Left => Some(Side::West),
            Self::Auto => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum ArrowheadsInput {
    None,
    Start,
    End,
    Both,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
pub(super) enum ArrowheadStyleInput {
    Arrow,
    Triangle,
    Dot,
}

impl ArrowheadStyleInput {
    pub(super) fn as_str(self) -> &'static str {
        match self {
            Self::Arrow => "arrow",
            Self::Triangle => "triangle",
            Self::Dot => "dot",
        }
    }
}

/// A filled freehand stroke outlines a shape: end it where it starts, so the
/// editor fills it (it leaves open strokes unfilled) and draws its outline.
fn close_filled_stroke(element: &mut Map<String, Value>) {
    let filled = element.get("backgroundColor").and_then(Value::as_str) != Some("transparent")
        && element.get("fillStyle").and_then(Value::as_str) != Some("none");
    let Some(Value::Array(points)) = element.get_mut("points") else {
        return;
    };
    if !filled || points.len() < 3 {
        return;
    }
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return;
    };
    let gap = |key: &str| first[key].as_f64().unwrap_or(0.0) - last[key].as_f64().unwrap_or(0.0);
    if gap("x").hypot(gap("y")) > 0.5 {
        let first = first.clone();
        points.push(first);
    }
}

/// The label and icon fields of a shape, shared by `draw_shapes` and
/// `apply_operations`.
#[derive(Debug, Clone, Default)]
pub(super) struct ShapeDecor {
    pub label: Option<String>,
    pub font_size: Option<f64>,
    pub min_font_size: Option<f64>,
    pub font_family: Option<FontFamily>,
    pub font_weight: Option<FontWeight>,
    pub text_align: Option<TextAlign>,
    pub label_color: Option<String>,
    pub icon: Option<String>,
    pub icon_position: Option<IconPositionInput>,
    pub icon_size: Option<f64>,
    pub auto_size: Option<bool>,
}

impl ShapeOp {
    fn decor(&mut self) -> ShapeDecor {
        ShapeDecor {
            label: self.label.take(),
            font_size: self.font_size,
            min_font_size: self.min_font_size,
            font_family: self.font_family,
            font_weight: self.font_weight,
            text_align: self.text_align,
            label_color: self.label_color.take(),
            icon: self.icon.take(),
            icon_position: self.icon_position,
            icon_size: self.icon_size,
            auto_size: self.auto_size,
        }
    }
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TextOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    pub x: f64,
    pub y: f64,
    #[schemars(description = "Text to show. Use \\n for line breaks; long lines wrap to `width`.")]
    pub text: String,
    #[schemars(
        description = "Wrap width in world units. Omit to size the box to the text without wrapping."
    )]
    pub width: Option<f64>,
    #[schemars(description = "Font size in world units (8-200). Default 20.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub font_size: Option<f64>,
    #[schemars(
        description = "sans (default), serif, mono, sketch (handwritten), display or script."
    )]
    pub font_family: Option<FontFamily>,
    #[schemars(description = "normal (default) or bold.")]
    pub font_weight: Option<FontWeight>,
    #[schemars(description = "normal (default) or italic.")]
    pub font_style: Option<FontStyle>,
    #[schemars(description = "left (default), center or right.")]
    pub text_align: Option<TextAlign>,
    #[schemars(description = "Stroke color is the text color.")]
    pub style: Option<ElementStyle>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CodeOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[schemars(
        description = "The code, with \\n between lines. Indentation is kept; long lines wrap to the width. Up to 50000 characters."
    )]
    pub code: String,
    #[schemars(
        description = "Colours the code: plain (default), javascript, typescript, json, python, sql, bash, yaml, rust, go, java, html or css."
    )]
    pub language: Option<String>,
    #[serde(default, alias = "w", deserialize_with = "lenient_f64")]
    #[schemars(
        description = "Width (alias w), 120-4000. Default 420. The height always fits the code."
    )]
    pub width: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    #[schemars(description = "Font size, 8-48. Default 14.")]
    pub font_size: Option<f64>,
    #[schemars(description = "dark (default) or light.")]
    pub theme: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct TableOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[schemars(
        description = "The cells, row by row, such as [[\"Service\", \"RPS\"], [\"API\", \"12k\"]]. Shorter rows are padded with empty cells. Up to 100 rows, 20 columns and 2000 characters a cell; text wraps inside its column."
    )]
    pub rows: Vec<Vec<String>>,
    #[schemars(
        description = "Width of each column, 40-2000, one per column. Default 140 each, or `width` shared equally."
    )]
    pub column_widths: Option<Vec<f64>>,
    #[serde(default, alias = "w", deserialize_with = "lenient_f64")]
    #[schemars(
        description = "Total width (alias w), shared equally by the columns. Ignored with columnWidths."
    )]
    pub width: Option<f64>,
    #[serde(default, deserialize_with = "lenient_f64")]
    #[schemars(description = "Font size, 8-48. Default 16.")]
    pub font_size: Option<f64>,
    #[schemars(
        description = "Show the first row as a bold header on a shaded band. Default true."
    )]
    pub header_row: Option<bool>,
    #[schemars(
        description = "Stroke color is the text and grid colour; backgroundColor fills the table."
    )]
    pub style: Option<ElementStyle>,
}

/// Layout of an entity, matching the UI's `entityBox.ts` so the canvas
/// recognises it (a rectangle, a line and two free texts in one group).
const ENTITY_MIN_WIDTH: f64 = 200.0;
const ENTITY_MAX_AUTO_WIDTH: f64 = 480.0;
const ENTITY_MIN_HEIGHT: f64 = 160.0;
const ENTITY_HEADER: f64 = 48.0;
const ENTITY_PADDING: f64 = 16.0;
const ENTITY_BOTTOM_PADDING: f64 = ENTITY_PADDING / 2.0;
const ENTITY_MAX_FIELDS: usize = 200;

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct EntityOp {
    #[serde(rename = "ref")]
    #[schemars(
        description = "Name for the entity, unique in this batch. It names the entity's box, so connectors can attach to it."
    )]
    pub reference: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[schemars(description = "Entity name shown bold in the title row, such as \"User\".")]
    pub title: String,
    #[schemars(
        description = "One string per field, top to bottom, such as \"id: uuid PK\" or \"email: text\". Each becomes a \"- \" row. Default [\"id\"]."
    )]
    pub fields: Option<Vec<String>>,
    #[serde(default, alias = "w", deserialize_with = "lenient_f64")]
    #[schemars(
        description = "Width (alias w), at least 200. Omit to fit the longest row (up to 480; longer rows wrap)."
    )]
    pub width: Option<f64>,
    #[serde(default, alias = "h", deserialize_with = "lenient_f64")]
    #[schemars(
        description = "Height (alias h), at least 160. The box grows anyway when the fields need more room."
    )]
    pub height: Option<f64>,
    #[schemars(description = "Font size of the title and fields (8-200). Default 20.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub font_size: Option<f64>,
    #[schemars(
        description = "sans (default), serif, mono, sketch (handwritten), display or script."
    )]
    pub font_family: Option<FontFamily>,
    #[schemars(
        description = "Style of the box. Its stroke colour is also the colour of the text and the divider."
    )]
    pub style: Option<ElementStyle>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct IconOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[serde(alias = "icon")]
    #[schemars(
        description = "Icon ID from search_icons, such as \"logos/apachekafka\" (alias icon)."
    )]
    pub icon_id: String,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[schemars(description = "Width and height, 16-1024. Default 64.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub size: Option<f64>,
    #[schemars(description = "Optional label centred under the icon; it moves with the icon.")]
    pub label: Option<String>,
    #[schemars(
        description = "Hex colour such as \"#1971c2\" for icons that follow the stroke colour. Logos keep their brand colours."
    )]
    pub color: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ConnectorOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(description = "arrow (default) or line.")]
    pub kind: Option<ConnectorKind>,
    #[serde(alias = "startElementId")]
    #[schemars(
        description = "Element ID or ref the connector starts at (alias startElementId). The end snaps to the edge facing the other end, and arrows stay attached when the element moves."
    )]
    pub from: Option<String>,
    #[serde(alias = "endElementId")]
    #[schemars(description = "Element ID or ref the connector ends at (alias endElementId).")]
    pub to: Option<String>,
    #[schemars(description = "Start point in world coordinates. Required when from is not given.")]
    pub start: Option<PointInput>,
    #[schemars(description = "End point in world coordinates. Required when to is not given.")]
    pub end: Option<PointInput>,
    pub style: Option<ElementStyle>,
    #[schemars(
        description = "Text on the connector, on a white background so the line does not run through it. Arrows only; it moves with the arrow."
    )]
    pub label: Option<String>,
    #[schemars(description = "Label font size, 8-200. Default 16.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub font_size: Option<f64>,
    #[schemars(
        description = "Where the label sits along the path, 0 (start) to 1 (end). Default: the middle, where the editor keeps it after a move."
    )]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub label_position: Option<f64>,
    #[schemars(
        description = "orthogonal (default for arrows): right-angle route around other shapes. curved: the same route, smoothed. straight (default for lines): a direct line."
    )]
    pub routing: Option<RoutingInput>,
    #[schemars(
        description = "Side of the from element to attach to: top, right, bottom, left or auto (default, picks the best)."
    )]
    pub start_side: Option<SideInput>,
    #[schemars(
        description = "Side of the to element to attach to: top, right, bottom, left or auto (default)."
    )]
    pub end_side: Option<SideInput>,
    #[schemars(description = "Arrowheads: end (default for arrows), start, both or none.")]
    pub arrowheads: Option<ArrowheadsInput>,
    #[schemars(
        description = "Arrowhead shape: arrow (open chevron, default), triangle (filled) or dot."
    )]
    pub arrowhead_style: Option<ArrowheadStyleInput>,
    #[schemars(description = "Draw the connector dashed (same as style.strokeStyle \"dashed\").")]
    pub dashed: Option<bool>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct FreehandOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(description = "2-500 absolute world-coordinate points.")]
    pub points: Vec<PointInput>,
    pub style: Option<ElementStyle>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct FrameOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(description = "Frame label, 1-80 characters. Defaults to \"Frame N\".")]
    pub name: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[serde(alias = "w")]
    #[schemars(description = "Width (alias w), at least 20.")]
    pub width: f64,
    #[serde(alias = "h")]
    #[schemars(description = "Height (alias h), at least 20.")]
    pub height: f64,
    #[schemars(description = "Border and name colour, hex. Default teal (#0f766e).")]
    pub stroke_color: Option<String>,
    #[schemars(
        description = "Fill, hex such as \"#e7f5ff\", or \"transparent\". Default a faint teal tint."
    )]
    pub background_color: Option<String>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct ImageOp {
    #[serde(rename = "ref")]
    #[schemars(description = REF_DESCRIPTION)]
    pub reference: Option<String>,
    #[schemars(
        description = "Public http(s) URL of a PNG, JPEG, GIF or WebP image. Give url or data, not both."
    )]
    pub url: Option<String>,
    #[schemars(
        description = "Base64-encoded image bytes, or a data: URL. Give url or data, not both."
    )]
    pub data: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    pub x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    pub y: f64,
    #[schemars(
        description = "Display width. Give only width or only height to keep the aspect ratio; omit both to fit within 800x800."
    )]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub width: Option<f64>,
    #[schemars(description = "Display height.")]
    #[serde(default, deserialize_with = "lenient_f64")]
    pub height: Option<f64>,
}

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct IdsOp {
    #[serde(alias = "elementIds")]
    #[schemars(description = "Element IDs or refs (alias elementIds).")]
    pub ids: Vec<String>,
}

/// An image whose bytes are already stored, ready to place.
#[derive(Debug, Clone)]
pub(super) struct ResolvedImage {
    pub asset_id: String,
    pub mime_type: String,
    pub natural_width: f64,
    pub natural_height: f64,
    pub width: f64,
    pub height: f64,
}

/// Applies operations to an in-memory copy of a board.
pub(super) struct Planner<'a> {
    operation_id: &'a str,
    board: Vec<Value>,
    original_ids: HashSet<String>,
    original_z: HashMap<String, i64>,
    touched: Vec<String>,
    deleted: Vec<String>,
    refs: BTreeMap<String, String>,
    declared: HashMap<String, usize>,
    current: usize,
    next_identity: usize,
    z_index: i64,
    groups_made: usize,
    images: HashMap<usize, ResolvedImage>,
    /// Geometry before the batch, to tell what moved.
    original_geometry: HashMap<String, [f64; 5]>,
    /// Connectors made in this batch, routed once all operations are in.
    route_prefs: HashMap<String, RoutePref>,
    /// Warnings of the operation being applied.
    warnings: Vec<Value>,
    /// Warnings found after all operations, with the operation they belong to.
    late_warnings: Vec<(usize, Value)>,
}

/// An operation that could not be applied.
#[derive(Debug)]
pub(super) struct OpFailure {
    pub index: usize,
    pub op: &'static str,
    pub error: AppError,
}

impl OpFailure {
    /// The error for `apply_operations`: which operation failed, and that
    /// nothing was saved.
    pub(super) fn into_batch_error(self) -> AppError {
        let prefix = format!("ops[{}] ({}): ", self.index, self.op);
        let suffix = " Nothing was applied.";
        match self.error {
            AppError::BadRequest(m) => AppError::BadRequest(format!("{prefix}{m}{suffix}")),
            AppError::NotFound(m) => AppError::NotFound(format!("{prefix}{m}{suffix}")),
            AppError::Forbidden(m) => AppError::Forbidden(format!("{prefix}{m}{suffix}")),
            AppError::PayloadTooLarge(m) => {
                AppError::PayloadTooLarge(format!("{prefix}{m}{suffix}"))
            }
            other => other,
        }
    }
}

/// What a planned batch writes, and what each operation did.
pub(super) struct Plan {
    pub upserts: Vec<Value>,
    pub deleted: Vec<String>,
    pub refs: BTreeMap<String, String>,
    pub results: Vec<Value>,
}

impl<'a> Planner<'a> {
    /// Starts from the board's elements. Refs are checked up front: each
    /// may be declared once.
    pub(super) fn new(
        board: Vec<Value>,
        operation_id: &'a str,
        ops: &[Operation],
    ) -> Result<Self, OpFailure> {
        let mut declared = HashMap::new();
        for (index, op) in ops.iter().enumerate() {
            let Some(name) = op.declared_ref() else {
                continue;
            };
            let fail = |message: String| OpFailure {
                index,
                op: op.name(),
                error: AppError::BadRequest(message),
            };
            if name.is_empty() || name.chars().count() > 64 {
                return Err(fail("A ref must have 1 to 64 characters.".into()));
            }
            if let Some(first) = declared.insert(name.to_owned(), index) {
                return Err(fail(format!(
                    "The ref \"{name}\" is already defined by ops[{first}]."
                )));
            }
        }
        let original_ids = board
            .iter()
            .filter_map(|e| e["id"].as_str().map(str::to_owned))
            .collect();
        let original_z = board
            .iter()
            .filter_map(|e| Some((e["id"].as_str()?.to_owned(), e["zIndex"].as_i64()?)))
            .collect();
        let z_index = next_z_index(&board);
        let original_geometry = Self::geometry_snapshot(&board);
        Ok(Self {
            operation_id,
            board,
            original_ids,
            original_z,
            touched: Vec::new(),
            deleted: Vec::new(),
            refs: BTreeMap::new(),
            declared,
            current: 0,
            next_identity: 0,
            z_index,
            groups_made: 0,
            images: HashMap::new(),
            original_geometry,
            route_prefs: HashMap::new(),
            warnings: Vec::new(),
            late_warnings: Vec::new(),
        })
    }

    pub(super) fn with_images(mut self, images: HashMap<usize, ResolvedImage>) -> Self {
        self.images = images;
        self
    }

    /// Applies every operation, stopping at the first failure.
    pub(super) fn run(mut self, ops: Vec<Operation>) -> Result<Plan, OpFailure> {
        self.warnings.clear();
        let mut results = Vec::with_capacity(ops.len());
        for (index, op) in ops.into_iter().enumerate() {
            self.current = index;
            let name = op.name();
            let reference = op.declared_ref().map(str::to_owned);
            let mut result = self.apply(op).map_err(|error| OpFailure {
                index,
                op: name,
                error,
            })?;
            if let (Some(reference), Some(id)) = (reference, result["elementId"].as_str()) {
                self.refs.insert(reference.clone(), id.to_owned());
                result["ref"] = json!(reference);
            }
            result["index"] = json!(index);
            result["op"] = json!(name);
            if !self.warnings.is_empty() {
                result["warnings"] = Value::Array(std::mem::take(&mut self.warnings));
            }
            results.push(result);
        }
        self.finish_routes()?;
        for (index, warning) in std::mem::take(&mut self.late_warnings) {
            if let Some(result) = results.get_mut(index) {
                match result.get_mut("warnings").and_then(Value::as_array_mut) {
                    Some(list) => list.push(warning),
                    None => result["warnings"] = json!([warning]),
                }
            }
        }
        let touched: HashSet<&str> = self.touched.iter().map(String::as_str).collect();
        let upserts = self
            .board
            .iter()
            .filter(|e| e["id"].as_str().is_some_and(|id| touched.contains(id)))
            .cloned()
            .collect();
        Ok(Plan {
            upserts,
            deleted: self.deleted,
            refs: self.refs,
            results,
        })
    }

    fn apply(&mut self, op: Operation) -> AppResult<Value> {
        match op {
            Operation::Shape(op) => self.shape(op),
            Operation::Text(op) => self.text(op),
            Operation::Code(op) => self.code(op),
            Operation::Table(op) => self.table(op),
            Operation::Entity(op) => self.entity(op),
            Operation::Icon(op) => self.icon(op),
            Operation::Connector(op) => self.connector(op),
            Operation::Freehand(op) => self.freehand(op),
            Operation::Frame(op) => self.frame(op),
            Operation::Image(op) => self.image(op),
            Operation::Update(op) => self.update(op),
            Operation::Delete(op) => self.delete(op),
            Operation::Group(op) => self.group(op),
            Operation::Ungroup(op) => self.ungroup(op),
        }
    }

    /// An element ID, or the element a ref names. A ref declared by a later
    /// operation is an error, not a lookup that happens to miss.
    fn resolve(&self, id_or_ref: &str) -> AppResult<String> {
        if let Some(id) = self.refs.get(id_or_ref) {
            if !self.exists(id) {
                return Err(AppError::BadRequest(format!(
                    "The ref \"{id_or_ref}\" names an element deleted earlier in this batch."
                )));
            }
            return Ok(id.clone());
        }
        if let Some(&index) = self.declared.get(id_or_ref) {
            if index >= self.current {
                return Err(AppError::BadRequest(format!(
                    "The ref \"{id_or_ref}\" is used before ops[{index}] defines it. Refs can only point back to earlier operations."
                )));
            }
        }
        if self.exists(id_or_ref) {
            return Ok(id_or_ref.to_owned());
        }
        Err(AppError::NotFound(format!(
            "No element or ref \"{id_or_ref}\" on this board."
        )))
    }

    fn exists(&self, id: &str) -> bool {
        self.board.iter().any(|e| e["id"].as_str() == Some(id))
    }

    fn get(&self, id: &str) -> Option<&Value> {
        self.board.iter().find(|e| e["id"].as_str() == Some(id))
    }

    /// Gives a new element its stable ID: the same batch retried produces
    /// the same IDs, so a retry overwrites instead of duplicating.
    fn identify(&mut self, element: &mut Map<String, Value>) -> String {
        assign_mcp_identity(element, self.operation_id, self.next_identity);
        self.next_identity += 1;
        element["id"].as_str().unwrap_or_default().to_owned()
    }

    fn take_z(&mut self) -> i64 {
        let z = self.z_index;
        self.z_index += 1;
        z
    }

    /// Adds a new element: keeps the z order of a retried element and joins
    /// the innermost frame under its centre.
    fn place(&mut self, mut element: Map<String, Value>) {
        if let Some(z) = element["id"]
            .as_str()
            .and_then(|id| self.original_z.get(id))
        {
            element.insert("zIndex".into(), json!(z));
        }
        frames::Frames::of(&self.board).attach(&mut element);
        self.upsert(Value::Object(element));
    }

    /// Writes an element into the working board and marks it for saving.
    fn upsert(&mut self, element: Value) {
        let id = element["id"].as_str().unwrap_or_default().to_owned();
        match self
            .board
            .iter_mut()
            .find(|e| e["id"].as_str() == Some(id.as_str()))
        {
            Some(existing) => *existing = element,
            None => self.board.push(element),
        }
        if !self.touched.contains(&id) {
            self.touched.push(id);
        }
    }

    fn remove(&mut self, id: &str) {
        self.board.retain(|e| e["id"].as_str() != Some(id));
        self.touched.retain(|touched| touched != id);
        if self.original_ids.contains(id) && !self.deleted.iter().any(|d| d == id) {
            self.deleted.push(id.to_owned());
        }
    }

    fn shape(&mut self, mut op: ShapeOp) -> AppResult<Value> {
        validate_geometry(op.x, op.y, op.width, op.height)?;
        if op.width <= 0.0 || op.height <= 0.0 {
            return Err(AppError::BadRequest(
                "Shape width and height must be positive.".into(),
            ));
        }
        let kind = match op.shape.unwrap_or(ShapeKind::Rectangle) {
            ShapeKind::Rectangle => "rectangle",
            ShapeKind::Ellipse => "ellipse",
            ShapeKind::Diamond => "diamond",
        };
        let z = self.take_z();
        let mut element = base_element(kind, op.x, op.y, op.width, op.height, z);
        let id = self.identify(&mut element);
        apply_style(&mut element, op.style.take());
        let (extras, mut result) = self.decorate_shape(&mut element, op.decor())?;
        self.place(element);
        for extra in extras {
            self.place(extra);
        }
        result["elementId"] = json!(id);
        Ok(result)
    }

    fn text(&mut self, op: TextOp) -> AppResult<Value> {
        validate_coordinate(op.x)?;
        validate_coordinate(op.y)?;
        if op.text.trim().is_empty() || op.text.chars().count() > 20_000 {
            return Err(AppError::BadRequest(
                "Text must contain 1 to 20000 characters.".into(),
            ));
        }
        if let Some(width) = op.width {
            if !width.is_finite() || !(24.0..=100_000.0).contains(&width) {
                return Err(AppError::BadRequest(
                    "Text width must be between 24 and 100000.".into(),
                ));
            }
        }
        let z = self.take_z();
        let mut element = base_element("text", op.x, op.y, op.width.unwrap_or(160.0), 26.0, z);
        let id = self.identify(&mut element);
        element.insert("text".into(), json!(op.text));
        element.insert("fontSize".into(), json!(20));
        element.insert("fontFamily".into(), json!("sans"));
        element.insert("fontWeight".into(), json!("normal"));
        element.insert("fontStyle".into(), json!("normal"));
        element.insert("textAlign".into(), json!("left"));
        element.insert("verticalAlign".into(), json!("top"));
        // A given width wraps the text (fixed box); otherwise the box hugs it.
        element.insert("autoResize".into(), json!(op.width.is_none()));
        TextFont {
            font_size: op.font_size,
            font_family: op.font_family,
            font_weight: op.font_weight,
            font_style: op.font_style,
            text_align: op.text_align,
        }
        .apply(&mut element)?;
        apply_style(&mut element, op.style);
        fit_text_box(&mut element);
        self.place(element);
        Ok(json!({ "elementId": id }))
    }

    fn code(&mut self, op: CodeOp) -> AppResult<Value> {
        validate_coordinate(op.x)?;
        validate_coordinate(op.y)?;
        if op.code.trim().is_empty() || op.code.chars().count() > CODE_TEXT_MAX {
            return Err(AppError::BadRequest(format!(
                "Code must contain 1 to {CODE_TEXT_MAX} characters."
            )));
        }
        let language = op.language.as_deref().unwrap_or("plain");
        if !CODE_LANGUAGES.contains(&language) {
            return Err(AppError::BadRequest(format!(
                "language must be one of {}.",
                CODE_LANGUAGES.join(", ")
            )));
        }
        let width = op.width.unwrap_or(420.0);
        if !width.is_finite() || !(120.0..=4000.0).contains(&width) {
            return Err(AppError::BadRequest(
                "Code block width must be between 120 and 4000.".into(),
            ));
        }
        let font_size = op.font_size.unwrap_or(14.0);
        if !font_size.is_finite() || !(8.0..=48.0).contains(&font_size) {
            return Err(AppError::BadRequest(
                "Code block fontSize must be between 8 and 48.".into(),
            ));
        }
        let theme = op.theme.as_deref().unwrap_or("dark");
        if !matches!(theme, "dark" | "light") {
            return Err(AppError::BadRequest(
                "Code block theme must be dark or light.".into(),
            ));
        }
        let height = super::render::code_block_height(&op.code, width, font_size);
        let z = self.take_z();
        let mut element = base_element("code", op.x, op.y, width, height, z);
        let id = self.identify(&mut element);
        element.insert("text".into(), json!(op.code));
        element.insert("language".into(), json!(language));
        element.insert("fontSize".into(), json!(font_size));
        if theme == "light" {
            element.insert("codeTheme".into(), json!("light"));
        }
        element.insert("strokeWidth".into(), json!(1));
        element.insert("roundness".into(), json!("round"));
        self.place(element);
        Ok(json!({ "elementId": id }))
    }

    fn table(&mut self, op: TableOp) -> AppResult<Value> {
        validate_coordinate(op.x)?;
        validate_coordinate(op.y)?;
        let columns = op.rows.iter().map(Vec::len).max().unwrap_or(0);
        if op.rows.is_empty()
            || op.rows.len() > TABLE_MAX_ROWS
            || columns == 0
            || columns > TABLE_MAX_COLUMNS
        {
            return Err(AppError::BadRequest(format!(
                "A table needs 1 to {TABLE_MAX_ROWS} rows and 1 to {TABLE_MAX_COLUMNS} columns."
            )));
        }
        if op
            .rows
            .iter()
            .flatten()
            .any(|cell| cell.encode_utf16().count() > TABLE_CELL_MAX)
        {
            return Err(AppError::BadRequest(format!(
                "Table cells hold at most {TABLE_CELL_MAX} characters."
            )));
        }
        let column_widths = match (&op.column_widths, op.width) {
            (Some(widths), _) => {
                if widths.len() != columns {
                    return Err(AppError::BadRequest(format!(
                        "columnWidths needs one width per column ({columns})."
                    )));
                }
                widths.clone()
            }
            (None, Some(width)) => vec![width / columns as f64; columns],
            (None, None) => vec![140.0; columns],
        };
        if column_widths
            .iter()
            .any(|w| !w.is_finite() || !(40.0..=2000.0).contains(w))
        {
            return Err(AppError::BadRequest(
                "Each column must be 40 to 2000 wide.".into(),
            ));
        }
        let font_size = op.font_size.unwrap_or(16.0);
        if !font_size.is_finite() || !(8.0..=48.0).contains(&font_size) {
            return Err(AppError::BadRequest(
                "Table fontSize must be between 8 and 48.".into(),
            ));
        }
        let cells: Vec<Vec<String>> = op
            .rows
            .into_iter()
            .map(|mut row| {
                row.resize(columns, String::new());
                row
            })
            .collect();
        let width: f64 = column_widths.iter().sum();
        let z = self.take_z();
        let mut element = base_element("table", op.x, op.y, width, 0.0, z);
        let id = self.identify(&mut element);
        element.insert("cells".into(), json!(cells));
        element.insert("columnWidths".into(), json!(column_widths));
        element.insert("fontSize".into(), json!(font_size));
        if op.header_row == Some(false) {
            element.insert("headerRow".into(), json!(false));
        }
        element.insert("backgroundColor".into(), json!("#ffffff"));
        element.insert("strokeWidth".into(), json!(1));
        element.insert("roundness".into(), json!("round"));
        apply_style(&mut element, op.style);
        let layout = super::render::table_layout(&Value::Object(element.clone()));
        let height = layout.row_edges.last().copied().unwrap_or(op.y) - op.y;
        element.insert("height".into(), json!(height));
        self.place(element);
        Ok(json!({ "elementId": id }))
    }

    fn entity(&mut self, op: EntityOp) -> AppResult<Value> {
        validate_coordinate(op.x)?;
        validate_coordinate(op.y)?;
        let title = op.title.trim();
        if title.is_empty() || title.chars().count() > 200 || title.contains('\n') {
            return Err(AppError::BadRequest(
                "An entity's title must be one line of 1 to 200 characters.".into(),
            ));
        }
        let fields = op.fields.unwrap_or_else(|| vec!["id".into()]);
        if fields.len() > ENTITY_MAX_FIELDS {
            return Err(AppError::BadRequest(format!(
                "An entity can have at most {ENTITY_MAX_FIELDS} fields."
            )));
        }
        let mut rows = Vec::with_capacity(fields.len());
        for field in &fields {
            let field = field.trim();
            let field = field.strip_prefix('-').map_or(field, str::trim_start);
            if field.is_empty() || field.chars().count() > 500 || field.contains('\n') {
                return Err(AppError::BadRequest(
                    "Each entity field must be one line of 1 to 500 characters.".into(),
                ));
            }
            rows.push(format!("- {field}"));
        }
        let fields_text = if rows.is_empty() {
            "-".to_owned()
        } else {
            rows.join("\n")
        };
        if let Some(width) = op.width {
            if !width.is_finite() || width < ENTITY_MIN_WIDTH {
                return Err(AppError::BadRequest(format!(
                    "An entity must be at least {ENTITY_MIN_WIDTH} wide."
                )));
            }
        }
        if let Some(height) = op.height {
            if !height.is_finite() || height < ENTITY_MIN_HEIGHT {
                return Err(AppError::BadRequest(format!(
                    "An entity must be at least {ENTITY_MIN_HEIGHT} tall."
                )));
            }
        }
        let font = |weight: &str, align: &str, text: &str, width: f64| -> AppResult<_> {
            let mut element = base_element("text", 0.0, 0.0, width, 26.0, 0);
            element.insert("text".into(), json!(text));
            element.insert("fontSize".into(), json!(20));
            element.insert("fontFamily".into(), json!("sans"));
            element.insert("fontWeight".into(), json!(weight));
            element.insert("fontStyle".into(), json!("normal"));
            element.insert("textAlign".into(), json!(align));
            element.insert("verticalAlign".into(), json!("top"));
            element.insert("autoResize".into(), json!(false));
            TextFont {
                font_size: op.font_size,
                font_family: op.font_family,
                ..TextFont::default()
            }
            .apply(&mut element)?;
            Ok(element)
        };

        // Width: as given, or wide enough for the longest row.
        let width = match op.width {
            Some(width) => width,
            None => {
                let mut widest = 0.0_f64;
                for (weight, text) in [("bold", title), ("normal", fields_text.as_str())] {
                    let mut probe = font(weight, "left", text, 0.0)?;
                    probe.insert("autoResize".into(), json!(true));
                    fit_text_box(&mut probe);
                    widest = widest.max(probe["width"].as_f64().unwrap_or(0.0));
                }
                (widest + ENTITY_PADDING * 2.0 + 4.0)
                    .ceil()
                    .clamp(ENTITY_MIN_WIDTH, ENTITY_MAX_AUTO_WIDTH)
            }
        };
        let inner = width - ENTITY_PADDING * 2.0;

        let mut heading = font("bold", "center", title, inner)?;
        let line_height = heading["fontSize"].as_f64().unwrap_or(20.0) * 1.3;
        let mut fields = font("normal", "left", &fields_text, inner)?;
        fit_text_box(&mut fields);
        let fields_needed = fields["height"].as_f64().unwrap_or(line_height);
        // The field list fills the body; the box grows to fit every row.
        let height = op
            .height
            .unwrap_or(ENTITY_MIN_HEIGHT)
            .max(ENTITY_HEADER + ENTITY_BOTTOM_PADDING + fields_needed + ENTITY_BOTTOM_PADDING)
            .ceil();
        validate_geometry(op.x, op.y, width, height)?;

        let group_id = self.next_group_id();
        let z = self.take_z();
        let mut entity_box = base_element("rectangle", op.x, op.y, width, height, z);
        let box_id = self.identify(&mut entity_box);
        apply_style(&mut entity_box, op.style);
        entity_box.insert("groupId".into(), json!(group_id));
        let stroke = entity_box["strokeColor"].clone();
        let stroke_width = entity_box["strokeWidth"].clone();
        let roughness = entity_box["roughness"].clone();
        let opacity = entity_box["opacity"].clone();
        let part = |planner: &mut Self, element: &mut Map<String, Value>, x: f64, y: f64| {
            element.insert("x".into(), json!(x));
            element.insert("y".into(), json!(y));
            element.insert("zIndex".into(), json!(planner.take_z()));
            element.insert("strokeColor".into(), stroke.clone());
            element.insert("opacity".into(), opacity.clone());
            element.insert("groupId".into(), json!(group_id));
            planner.identify(element)
        };

        heading.insert("height".into(), json!(line_height));
        let title_id = part(
            self,
            &mut heading,
            op.x + ENTITY_PADDING,
            op.y + (ENTITY_HEADER - line_height) / 2.0,
        );

        let mut divider = base_element("line", 0.0, 0.0, width, 0.0, 0);
        divider.insert(
            "points".into(),
            json!([{"x": 0, "y": 0}, {"x": width, "y": 0}]),
        );
        divider.insert("startBinding".into(), Value::Null);
        divider.insert("endBinding".into(), Value::Null);
        divider.insert("strokeWidth".into(), stroke_width);
        divider.insert("roughness".into(), roughness);
        let divider_id = part(self, &mut divider, op.x, op.y + ENTITY_HEADER);

        fields.insert(
            "height".into(),
            json!(height - ENTITY_HEADER - ENTITY_PADDING),
        );
        let fields_id = part(
            self,
            &mut fields,
            op.x + ENTITY_PADDING,
            op.y + ENTITY_HEADER + ENTITY_BOTTOM_PADDING,
        );

        for element in [entity_box, heading, divider, fields] {
            self.place(element);
        }
        Ok(json!({
            "elementId": box_id,
            "titleId": title_id,
            "dividerId": divider_id,
            "fieldsId": fields_id,
            "groupId": group_id,
        }))
    }

    /// A fresh group ID. The first keeps the single-tool ID, so retries match.
    fn next_group_id(&mut self) -> String {
        let group_id = match self.groups_made {
            0 => groups::group_id(self.operation_id),
            n => groups::group_id(&format!("{}:{n}", self.operation_id)),
        };
        self.groups_made += 1;
        group_id
    }

    fn icon(&mut self, op: IconOp) -> AppResult<Value> {
        let size = op.size.unwrap_or(icons::DEFAULT_SIZE);
        if !size.is_finite() || !(16.0..=1024.0).contains(&size) {
            return Err(AppError::BadRequest(
                "Icon size must be between 16 and 1024.".into(),
            ));
        }
        validate_geometry(op.x, op.y, size, size)?;
        let icon = icons::ICONS
            .iter()
            .find(|icon| icon.id == op.icon_id)
            .ok_or_else(|| {
                AppError::BadRequest(format!(
                    "No icon has the id \"{}\". Use search_icons to find one.",
                    op.icon_id
                ))
            })?;
        let label = op
            .label
            .as_deref()
            .map(str::trim)
            .filter(|label| !label.is_empty());
        if label.is_some_and(|label| label.chars().count() > icons::MAX_LABEL_CHARS) {
            return Err(AppError::BadRequest(format!(
                "Labels can have up to {} characters.",
                icons::MAX_LABEL_CHARS
            )));
        }
        if let Some(color) = op.color.as_deref() {
            if !icons::valid_colour(color) {
                return Err(AppError::BadRequest(
                    "Colours must be hex values such as \"#1971c2\".".into(),
                ));
            }
        }
        let z = self.z_index;
        let operation_id = self.operation_id;
        let mut next = self.next_identity;
        let elements = icons::icon_elements(
            icon,
            op.x,
            op.y,
            size,
            label,
            op.color.as_deref(),
            z,
            &mut |element| {
                assign_mcp_identity(element, operation_id, next);
                next += 1;
            },
        );
        self.next_identity = next;
        self.z_index += elements.len() as i64;
        let element_id = elements[0]["id"].clone();
        let label_id = elements.get(1).map(|label| label["id"].clone());
        for element in elements {
            self.place(element);
        }
        Ok(json!({
            "elementId": element_id,
            "labelId": label_id,
            "name": icon.name,
        }))
    }

    fn freehand(&mut self, op: FreehandOp) -> AppResult<Value> {
        if op.points.len() < 2 || op.points.len() > 500 {
            return Err(AppError::BadRequest(
                "A freehand stroke requires between 2 and 500 points.".into(),
            ));
        }
        for point in &op.points {
            validate_point(point)?;
        }
        let min_x = op.points.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let min_y = op.points.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let max_x = op
            .points
            .iter()
            .map(|p| p.x)
            .fold(f64::NEG_INFINITY, f64::max);
        let max_y = op
            .points
            .iter()
            .map(|p| p.y)
            .fold(f64::NEG_INFINITY, f64::max);
        let points: Vec<Value> = op
            .points
            .iter()
            .map(|p| json!({"x": p.x - min_x, "y": p.y - min_y}))
            .collect();
        let width = (max_x - min_x).max(1.0);
        let height = (max_y - min_y).max(1.0);
        validate_geometry(min_x, min_y, width, height)?;
        let z = self.take_z();
        let mut element = base_element("freehand", min_x, min_y, width, height, z);
        let id = self.identify(&mut element);
        element.insert("points".into(), Value::Array(points));
        apply_style(&mut element, op.style);
        close_filled_stroke(&mut element);
        self.place(element);
        Ok(json!({ "elementId": id }))
    }

    fn frame(&mut self, op: FrameOp) -> AppResult<Value> {
        validate_geometry(op.x, op.y, op.width, op.height)?;
        if op.width < frames::MIN_FRAME_SIZE || op.height < frames::MIN_FRAME_SIZE {
            return Err(AppError::BadRequest(format!(
                "Frames must be at least {0}x{0}.",
                frames::MIN_FRAME_SIZE
            )));
        }
        let name = match op.name.as_deref().map(str::trim) {
            Some(name) if name.is_empty() || name.chars().count() > 80 => {
                return Err(AppError::BadRequest(
                    "Frame names must contain 1 to 80 characters.".into(),
                ));
            }
            Some(name) => name.to_owned(),
            None => frames::next_frame_name(&self.board),
        };
        let z = self.take_z();
        let mut frame = base_element("frame", op.x, op.y, op.width, op.height, z);
        let id = self.identify(&mut frame);
        frame.insert("name".into(), json!(name));
        frame.insert(
            "backgroundColor".into(),
            json!(op.background_color.as_deref().unwrap_or(frames::FRAME_FILL)),
        );
        frame.insert(
            "strokeColor".into(),
            json!(op.stroke_color.as_deref().unwrap_or(frames::FRAME_STROKE)),
        );
        frame.insert("strokeWidth".into(), json!(1.5));
        frame.insert("fillStyle".into(), json!("solid"));
        let captured = frames::capture(&self.board, &id, op.x, op.y, op.width, op.height);
        let captured_ids: Vec<Value> = captured.iter().map(|child| child["id"].clone()).collect();
        self.place(frame);
        for child in captured {
            self.upsert(child);
        }
        Ok(json!({
            "elementId": id,
            "frameId": id,
            "name": name,
            "capturedIds": captured_ids,
        }))
    }

    fn image(&mut self, op: ImageOp) -> AppResult<Value> {
        let resolved = self.images.get(&self.current).cloned().ok_or_else(|| {
            AppError::Internal(anyhow::anyhow!("image operation was not prepared"))
        })?;
        validate_geometry(op.x, op.y, resolved.width, resolved.height)?;
        let z = self.take_z();
        let mut element = base_element("image", op.x, op.y, resolved.width, resolved.height, z);
        let id = self.identify(&mut element);
        // Match the editor's image defaults: no border or fill.
        element.insert("strokeWidth".into(), json!(0));
        element.insert("backgroundColor".into(), json!("transparent"));
        element.insert("fillStyle".into(), json!("none"));
        element.insert("assetId".into(), json!(resolved.asset_id));
        element.insert("mimeType".into(), json!(resolved.mime_type));
        element.insert("naturalWidth".into(), json!(resolved.natural_width));
        element.insert("naturalHeight".into(), json!(resolved.natural_height));
        self.place(element);
        Ok(json!({
            "elementId": id,
            "image": {
                "mimeType": resolved.mime_type,
                "naturalWidth": resolved.natural_width,
                "naturalHeight": resolved.natural_height,
                "width": resolved.width,
                "height": resolved.height,
            },
        }))
    }

    fn update(&mut self, update: UpdateElementInput) -> AppResult<Value> {
        let id = self.resolve(&update.id)?;
        let original = self.get(&id).cloned().expect("resolved elements exist");
        if original["locked"].as_bool() == Some(true) {
            return Err(AppError::Forbidden(
                "Locked elements cannot be changed by an agent.".into(),
            ));
        }
        if let Some(x) = update.x {
            validate_coordinate(x)?;
        }
        if let Some(y) = update.y {
            validate_coordinate(y)?;
        }
        for dimension in [update.width, update.height].into_iter().flatten() {
            if !dimension.is_finite() || !(1.0..=MAX_COORDINATE).contains(&dimension) {
                return Err(AppError::BadRequest(
                    "Element dimensions must be between 1 and 1000000.".into(),
                ));
            }
        }
        if let Some(rotation) = update.rotation {
            validate_coordinate(rotation)?;
        }
        let font = TextFont {
            font_size: update.font_size,
            font_family: update.font_family,
            font_weight: update.font_weight,
            font_style: update.font_style,
            text_align: update.text_align,
        };
        let mut element = original
            .as_object()
            .cloned()
            .ok_or_else(|| AppError::BadRequest("Stored element is invalid.".into()))?;
        if update.x.is_none()
            && update.y.is_none()
            && update.width.is_none()
            && update.height.is_none()
            && update.rotation.is_none()
            && update.stroke_color.is_none()
            && update.background_color.is_none()
            && update.opacity.is_none()
            && update.stroke_width.is_none()
            && update.fill_style.is_none()
            && update.stroke_style.is_none()
            && update.roundness.is_none()
            && update.roughness.is_none()
            && update.text.is_none()
            && update.label.is_none()
            && font.is_empty()
        {
            return Err(AppError::BadRequest(
                "Each update must change at least one supported field.".into(),
            ));
        }
        let moved = update.x.is_some() || update.y.is_some();
        set_optional(&mut element, "x", update.x);
        set_optional(&mut element, "y", update.y);
        set_optional(&mut element, "width", update.width);
        set_optional(&mut element, "height", update.height);
        set_optional(&mut element, "rotation", update.rotation);
        set_optional_string(&mut element, "strokeColor", update.stroke_color);
        set_optional_string(&mut element, "backgroundColor", update.background_color);
        set_optional(&mut element, "opacity", update.opacity);
        set_optional(&mut element, "strokeWidth", update.stroke_width);
        set_optional_string(&mut element, "fillStyle", update.fill_style);
        set_optional_string(&mut element, "strokeStyle", update.stroke_style);
        set_optional_string(&mut element, "roundness", update.roundness);
        set_optional(&mut element, "roughness", update.roughness);
        let kind = element.get("type").and_then(Value::as_str).unwrap_or("");
        let is_code = kind == "code";
        let is_text = matches!(kind, "text" | "note");
        let text_changed = update.text.is_some();
        if let Some(text) = update.text {
            if !is_text && !is_code {
                return Err(AppError::BadRequest(
                    "Only text, note and code elements can have their text changed; use label for shapes, arrows and icons.".into(),
                ));
            }
            let max = if is_code { CODE_TEXT_MAX } else { 20_000 };
            if text.chars().count() > max {
                return Err(AppError::BadRequest(format!(
                    "Text must contain at most {max} characters."
                )));
            }
            element.insert("text".into(), json!(text));
        }
        if is_code && !font.is_empty() {
            return Err(AppError::BadRequest(
                "A code block keeps its own font. Change its text, position or width here.".into(),
            ));
        }
        // On a shape, arrow or icon, font fields style its label.
        let label_font = (!font.is_empty() && !is_text).then_some(font);
        if let Some(label_font) = &label_font {
            if !super::labels::is_label_container(&original) {
                return Err(AppError::BadRequest(
                    "Font fields apply only to text, notes and labels.".into(),
                ));
            }
            let _ = label_font;
        } else if !font.is_empty() {
            font.apply(&mut element)?;
        }
        // Keep free text boxes tall enough for their lines unless the caller
        // set the height explicitly.
        let text_layout_changed = text_changed
            || update.width.is_some()
            || font.font_size.is_some()
            || font.font_family.is_some()
            || font.font_weight.is_some();
        if element.get("type").and_then(Value::as_str) == Some("text")
            && update.height.is_none()
            && text_layout_changed
        {
            if update.width.is_some() {
                element.insert("autoResize".into(), json!(false));
            }
            fit_text_box(&mut element);
        }
        // A code block's height always fits its code, as on the board.
        if is_code && (text_changed || update.width.is_some()) {
            let value = Value::Object(element.clone());
            let height = super::render::code_block_height(
                value["text"].as_str().unwrap_or(""),
                value["width"].as_f64().unwrap_or(420.0),
                value["fontSize"].as_f64().unwrap_or(14.0),
            );
            element.insert("height".into(), json!(height));
        }
        let mut updates = vec![Value::Object(element)];
        let moved_ids: HashSet<String> = moved.then(|| id.clone()).into_iter().collect();
        frames::apply_moves(&self.board, &mut updates, &moved_ids)?;
        let before: Vec<Value> = updates
            .iter()
            .filter_map(|u| u["id"].as_str().and_then(|i| self.get(i)).cloned())
            .collect();
        for element in updates {
            self.upsert(element);
        }
        for element in &before {
            self.sync_dependents(element);
        }
        let mut result = json!({ "elementId": id });
        if update.label.is_some() || label_font.is_some() {
            let label_id = self.set_label(&id, update.label, label_font)?;
            result["labelId"] = json!(label_id);
        }
        Ok(result)
    }

    fn ids(&self, ids: &[String]) -> AppResult<Vec<String>> {
        if ids.is_empty() {
            return Err(AppError::BadRequest(
                "Provide at least one element ID.".into(),
            ));
        }
        let mut resolved = Vec::with_capacity(ids.len());
        for id in ids {
            let id = self.resolve(id)?;
            if resolved.contains(&id) {
                return Err(AppError::BadRequest("Duplicate element ID.".into()));
            }
            resolved.push(id);
        }
        Ok(resolved)
    }

    fn delete(&mut self, op: IdsOp) -> AppResult<Value> {
        let mut ids = self.ids(&op.ids)?;
        for id in &ids {
            if self
                .get(id)
                .is_some_and(|e| e["locked"].as_bool() == Some(true))
            {
                return Err(AppError::Forbidden(
                    "Locked elements cannot be deleted by an agent.".into(),
                ));
            }
        }
        // A shape's icon goes with it.
        let icons: Vec<String> = ids
            .iter()
            .filter_map(|id| self.get(id))
            .filter(|e| super::labels::is_shape(e))
            .filter_map(|shape| super::labels::shape_icon(&self.board, shape))
            .filter(|icon| icon["locked"].as_bool() != Some(true))
            .filter_map(|icon| icon["id"].as_str().map(str::to_owned))
            .filter(|icon| !ids.contains(icon))
            .collect();
        for icon in icons {
            if !ids.contains(&icon) {
                ids.push(icon);
            }
        }
        // Labels belong to their shape, icon or connector.
        let labels: Vec<String> = self
            .board
            .iter()
            .filter(|e| {
                e["type"] == "text"
                    && e["locked"].as_bool() != Some(true)
                    && e["containerId"]
                        .as_str()
                        .is_some_and(|container| ids.iter().any(|id| id == container))
            })
            .filter_map(|e| e["id"].as_str().map(str::to_owned))
            .filter(|label| !ids.contains(label))
            .collect();
        ids.extend(labels);
        let released = frames::release_children(&self.board, &ids);
        for element in released {
            self.upsert(element);
        }
        for id in &ids {
            self.remove(id);
        }
        Ok(json!({ "elementIds": ids }))
    }

    fn group(&mut self, op: IdsOp) -> AppResult<Value> {
        let requested = self.ids(&op.ids)?;
        let members = groups::with_whole_groups(&self.board, &requested)?;
        if members.len() < 2 {
            return Err(AppError::BadRequest(
                "Grouping needs at least 2 elements.".into(),
            ));
        }
        if groups::already_one_group(&self.board, &members) {
            return Err(AppError::BadRequest(
                "These elements already form one group.".into(),
            ));
        }
        let group_id = self.next_group_id();
        for element in groups::set_group(&self.board, &members, Some(&group_id)) {
            self.upsert(element);
        }
        Ok(json!({ "groupId": group_id, "elementIds": members }))
    }

    fn ungroup(&mut self, op: IdsOp) -> AppResult<Value> {
        let requested = self.ids(&op.ids)?;
        let grouped: Vec<String> = groups::with_whole_groups(&self.board, &requested)?
            .into_iter()
            .filter(|id| {
                self.get(id)
                    .is_some_and(|element| !element["groupId"].is_null())
            })
            .collect();
        let changed = groups::set_group(&self.board, &grouped, None);
        if changed.is_empty() {
            return Err(AppError::BadRequest(
                "None of these elements is in a group.".into(),
            ));
        }
        let ids: Vec<Value> = changed.iter().map(|e| e["id"].clone()).collect();
        for element in changed {
            self.upsert(element);
        }
        Ok(json!({ "elementIds": ids }))
    }
}

/// Why a run failed: before planning (access, the board) or at an operation.
#[derive(Debug)]
pub(super) enum RunError {
    Setup(AppError),
    Op(OpFailure),
}

impl From<AppError> for RunError {
    fn from(error: AppError) -> Self {
        Self::Setup(error)
    }
}

impl RunError {
    /// For a single-operation tool: the plain error, as before batching.
    pub(super) fn into_single(self) -> AppError {
        match self {
            Self::Setup(error) => error,
            Self::Op(failure) => failure.error,
        }
    }

    /// For `apply_operations`: the error names the operation that failed.
    pub(super) fn into_batch(self) -> AppError {
        match self {
            Self::Setup(error) => error,
            Self::Op(failure) => failure.into_batch_error(),
        }
    }
}

/// A saved batch: the write result plus refs and per-operation results.
pub(super) struct Outcome {
    pub result: Value,
    pub results: Vec<Value>,
}

/// Plans `ops` against the board and saves them as one revision.
pub(super) async fn run(
    app: &AppState,
    principal: &McpPrincipal,
    board_id: &str,
    base_revision: i64,
    client_operation_id: &str,
    tool: &'static str,
    ops: Vec<Operation>,
) -> Result<Outcome, RunError> {
    if !principal.has_scope(MCP_WRITE_SCOPE) {
        return Err(AppError::Forbidden(
            "This authorization does not include boards:write.".into(),
        )
        .into());
    }
    let access = crate::routes::mcp::require_ai_board_role(
        &app.db,
        board_id,
        &principal.user_id,
        BoardRole::Editor,
    )
    .await?;
    store::validate_client_operation_id(client_operation_id)?;
    if ops.is_empty() || ops.len() > MAX_OPERATIONS {
        return Err(AppError::BadRequest(format!(
            "Provide between 1 and {MAX_OPERATIONS} operations."
        ))
        .into());
    }
    let snapshot = collaboration::load_snapshot(app, board_id).await?;

    let images = if ops.iter().any(|op| matches!(op, Operation::Image(_))) {
        prepare_images(
            app,
            principal,
            board_id,
            &access.owner_id,
            client_operation_id,
            &snapshot.elements,
            &ops,
        )
        .await?
    } else {
        HashMap::new()
    };

    let plan = Planner::new(snapshot.elements, client_operation_id, &ops)
        .map_err(RunError::Op)?
        .with_images(images)
        .run(ops)
        .map_err(RunError::Op)?;
    if plan.upserts.len() > MAX_BATCH_ELEMENTS || plan.deleted.len() > MAX_BATCH_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "This batch changes more than {MAX_BATCH_ELEMENTS} elements. Split it into smaller batches."
        ))
        .into());
    }
    let mut result = apply_mcp_batch(
        app,
        principal,
        board_id,
        tool,
        client_operation_id,
        base_revision,
        plan.upserts,
        plan.deleted,
    )
    .await?;
    result["refs"] = json!(plan.refs);
    Ok(Outcome {
        result,
        results: plan.results,
    })
}

/// Stores the images of a batch before planning it. A dry run with
/// placeholder sizes first catches every other error, so a batch that would
/// fail does not fetch or store anything. An image already placed by an
/// earlier try of this batch is reused rather than stored again.
async fn prepare_images(
    app: &AppState,
    principal: &McpPrincipal,
    board_id: &str,
    owner_id: &str,
    client_operation_id: &str,
    board: &[Value],
    ops: &[Operation],
) -> Result<HashMap<usize, ResolvedImage>, RunError> {
    let placeholders: HashMap<usize, ResolvedImage> = ops
        .iter()
        .enumerate()
        .filter_map(|(index, op)| match op {
            Operation::Image(op) => Some((
                index,
                ResolvedImage {
                    asset_id: "pending".into(),
                    mime_type: "image/png".into(),
                    natural_width: 1.0,
                    natural_height: 1.0,
                    width: op.width.unwrap_or(100.0).max(1.0),
                    height: op.height.unwrap_or(100.0).max(1.0),
                },
            )),
            _ => None,
        })
        .collect();
    let dry_ops = ops.to_vec();
    let dry_run = Planner::new(board.to_vec(), client_operation_id, ops)
        .map_err(RunError::Op)?
        .with_images(placeholders)
        .run(dry_ops)
        .map_err(RunError::Op)?;

    let mut new_images = 0;
    let mut resolved = HashMap::new();
    for (index, op) in ops.iter().enumerate() {
        let Operation::Image(op) = op else {
            continue;
        };
        let element_id = dry_run.results[index]["elementId"]
            .as_str()
            .unwrap_or_default();
        if let Some(existing) = board.iter().find(|e| e["id"].as_str() == Some(element_id)) {
            let number = |key: &str| existing[key].as_f64().unwrap_or(1.0);
            resolved.insert(
                index,
                ResolvedImage {
                    asset_id: existing["assetId"].as_str().unwrap_or_default().to_owned(),
                    mime_type: existing["mimeType"].as_str().unwrap_or_default().to_owned(),
                    natural_width: number("naturalWidth"),
                    natural_height: number("naturalHeight"),
                    width: number("width"),
                    height: number("height"),
                },
            );
            continue;
        }
        new_images += 1;
        let image = image::prepare(app, principal, board_id, owner_id, board, new_images, op)
            .await
            .map_err(|error| {
                RunError::Op(OpFailure {
                    index,
                    op: "image",
                    error,
                })
            })?;
        resolved.insert(index, image);
    }
    Ok(resolved)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ops(value: Value) -> Vec<Operation> {
        serde_json::from_value(value).expect("operations parse")
    }

    fn plan(board: Vec<Value>, value: Value) -> Result<Plan, OpFailure> {
        let ops = ops(value);
        Planner::new(board, "batch-1", &ops)?.run(ops)
    }

    fn upserted<'a>(plan: &'a Plan, id: &str) -> &'a Value {
        plan.upserts
            .iter()
            .find(|e| e["id"].as_str() == Some(id))
            .unwrap_or_else(|| panic!("{id} was not upserted"))
    }

    fn existing(id: &str, kind: &str, x: f64, y: f64) -> Value {
        let mut element = base_element(kind, x, y, 100.0, 50.0, 7);
        element.insert("id".into(), json!(id));
        Value::Object(element)
    }

    #[test]
    fn refs_resolve_to_elements_created_earlier_in_the_batch() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "kafka", "x": 320, "y": 200, "w": 180, "h": 90},
                {"op": "shape", "ref": "flink", "x": 600, "y": 200, "w": 180, "h": 90},
                {"op": "connector", "ref": "edge", "from": "kafka", "to": "flink"}
            ]),
        )
        .unwrap();
        let kafka = plan.refs["kafka"].as_str();
        let flink = plan.refs["flink"].as_str();
        let arrow = upserted(&plan, &plan.refs["edge"]);
        assert_eq!(arrow["startBinding"]["elementId"], kafka);
        assert_eq!(arrow["endBinding"]["elementId"], flink);
        // Attached at the facing edges: kafka's right side to flink's left.
        assert_eq!(arrow["startBinding"]["side"], "e");
        assert_eq!(arrow["x"], json!(500.0));
        assert_eq!(arrow["width"], json!(100.0));
        assert_eq!(plan.results[2]["ref"], "edge");
        assert_eq!(plan.results[2]["index"], 2);
        assert_eq!(plan.upserts.len(), 3);
    }

    #[test]
    fn a_panel_holding_a_connector_end_is_not_a_crossing() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "panel", "x": 0, "y": 0, "w": 900, "h": 400,
                 "style": {"backgroundColor": "#f1f3f5"}},
                {"op": "shape", "ref": "a", "x": 60, "y": 150, "w": 180, "h": 90},
                {"op": "shape", "ref": "b", "x": 600, "y": 150, "w": 180, "h": 90},
                {"op": "connector", "from": "a", "to": "b"},
                // Into the panel from outside, to a shape inside it.
                {"op": "shape", "ref": "c", "x": 1000, "y": 150, "w": 180, "h": 90},
                {"op": "connector", "from": "c", "to": "b"}
            ]),
        )
        .unwrap();
        let warnings = &plan.results[5]["warnings"];
        assert!(
            warnings.is_null() || warnings.as_array().unwrap().is_empty(),
            "{warnings}"
        );
        let warnings = &plan.results[3]["warnings"];
        assert!(
            warnings.is_null() || warnings.as_array().unwrap().is_empty(),
            "{warnings}"
        );
    }

    #[test]
    fn connector_labels_take_a_font_size_and_frames_a_colour() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 180, "h": 90},
                {"op": "shape", "ref": "b", "x": 500, "y": 0, "w": 180, "h": 90},
                {"op": "connector", "ref": "e", "from": "a", "to": "b", "label": "yes", "fontSize": 22},
                {"op": "frame", "ref": "f", "x": -40, "y": -40, "w": 800, "h": 200,
                 "strokeColor": "#1971c2", "backgroundColor": "#e7f5ff"}
            ]),
        )
        .unwrap();
        let arrow = &plan.refs["e"];
        let label = plan
            .upserts
            .iter()
            .find(|e| e["containerId"].as_str() == Some(arrow.as_str()))
            .unwrap();
        assert_eq!(label["fontSize"], json!(22.0));
        let frame = upserted(&plan, &plan.refs["f"]);
        assert_eq!(frame["strokeColor"], "#1971c2");
        assert_eq!(frame["backgroundColor"], "#e7f5ff");
    }

    #[test]
    fn update_changes_outline_style() {
        let plan = plan(
            vec![existing("box", "rectangle", 0.0, 0.0)],
            json!([{"op": "update", "id": "box", "roughness": 1, "strokeWidth": 4,
                    "fillStyle": "hachure", "strokeStyle": "dashed", "roundness": "sharp"}]),
        )
        .unwrap();
        let box_ = upserted(&plan, "box");
        assert_eq!(box_["roughness"], json!(1.0));
        assert_eq!(box_["strokeWidth"], json!(4.0));
        assert_eq!(box_["fillStyle"], "hachure");
        assert_eq!(box_["strokeStyle"], "dashed");
        assert_eq!(box_["roundness"], "sharp");
    }

    #[test]
    fn code_ops_draw_a_fitted_code_block_the_schema_accepts() {
        let plan = plan(
            vec![],
            json!([
                {"op": "code", "ref": "api", "x": 10, "y": 20,
                 "code": "GET /api/boards\nAuthorization: Bearer <token>",
                 "language": "bash", "theme": "light"},
                {"op": "update", "id": "api", "text": "a\nb\nc\nd", "width": 300}
            ]),
        )
        .unwrap();
        let block = upserted(&plan, &plan.refs["api"]);
        assert_eq!(block["type"], "code");
        assert_eq!(block["language"], "bash");
        assert_eq!(block["codeTheme"], "light");
        assert_eq!(block["text"], "a\nb\nc\nd");
        // The update refits the height to four lines at the new width.
        assert_eq!(
            block["height"].as_f64().unwrap(),
            super::super::render::code_block_height("a\nb\nc\nd", 300.0, 14.0)
        );
        crate::editor::schema::element(block, "block").expect("valid element");
    }

    #[test]
    fn table_ops_draw_a_fitted_table_the_schema_accepts() {
        let created = plan(
            vec![],
            json!([
                {"op": "table", "ref": "caps", "x": 0, "y": 0, "width": 300,
                 "rows": [["Tier", "RPS", "Notes"], ["API", "12k"], ["DB", "3k", "primary + 2 replicas"]]}
            ]),
        )
        .unwrap();
        let table = upserted(&created, &created.refs["caps"]);
        assert_eq!(table["type"], "table");
        assert_eq!(table["cells"][1], json!(["API", "12k", ""]));
        assert_eq!(table["columnWidths"], json!([100.0, 100.0, 100.0]));
        assert_eq!(table["width"], 300.0);
        let bottom = *super::super::render::table_layout(table)
            .row_edges
            .last()
            .unwrap();
        assert_eq!(table["height"].as_f64().unwrap(), bottom);
        crate::editor::schema::element(table, "table").expect("valid element");

        let failure = plan(
            vec![],
            json!([{"op": "table", "x": 0, "y": 0, "rows": [["a", "b"]], "columnWidths": [100]}]),
        )
        .err()
        .expect("width count");
        assert!(failure.error.to_string().contains("one width per column"));
    }

    #[test]
    fn code_ops_refuse_unknown_languages_and_font_changes() {
        let failure = plan(
            vec![],
            json!([{"op": "code", "x": 0, "y": 0, "code": "x", "language": "cobol"}]),
        )
        .err()
        .expect("unknown language");
        assert_eq!(failure.op, "code");
        assert!(failure
            .error
            .to_string()
            .contains("language must be one of"));

        let failure = plan(
            vec![],
            json!([
                {"op": "code", "ref": "c", "x": 0, "y": 0, "code": "x"},
                {"op": "update", "id": "c", "fontFamily": "serif"}
            ]),
        )
        .err()
        .expect("font change");
        assert_eq!(failure.index, 1);
        assert!(failure.error.to_string().contains("keeps its own font"));
    }

    #[test]
    fn a_ref_used_before_its_definition_is_an_error() {
        let failure = plan(
            vec![],
            json!([
                {"op": "connector", "from": "kafka", "end": {"x": 0, "y": 0}},
                {"op": "shape", "ref": "kafka", "x": 0, "y": 0, "w": 10, "h": 10}
            ]),
        )
        .err()
        .expect("forward refs fail");
        assert_eq!((failure.index, failure.op), (0, "connector"));
        assert!(
            failure
                .error
                .to_string()
                .contains("used before ops[1] defines it"),
            "{}",
            failure.error
        );
    }

    #[test]
    fn duplicate_refs_and_unknown_ids_are_errors() {
        let failure = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 10, "h": 10}
            ]),
        )
        .err()
        .unwrap();
        assert_eq!(failure.index, 1);
        assert!(failure
            .error
            .to_string()
            .contains("already defined by ops[0]"));

        let failure = plan(vec![], json!([{"op": "delete", "ids": ["missing"]}]))
            .err()
            .unwrap();
        assert!(matches!(failure.error, AppError::NotFound(_)));
    }

    #[test]
    fn one_failing_operation_fails_the_whole_batch_and_names_it() {
        let board = vec![existing("keep", "rectangle", 0.0, 0.0)];
        let failure = plan(
            board,
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "update", "id": "keep", "x": 50},
                {"op": "shape", "x": 0, "y": 0, "w": -5, "h": 10}
            ]),
        )
        .err()
        .expect("negative width fails");
        assert_eq!((failure.index, failure.op), (2, "shape"));
        // No plan comes back, so nothing reaches the board.
        let error = failure.into_batch_error().to_string();
        assert_eq!(
            error,
            "ops[2] (shape): Shape width and height must be positive. Nothing was applied."
        );
    }

    #[test]
    fn updates_and_deletes_see_earlier_operations() {
        let board = vec![existing("old", "rectangle", 0.0, 0.0)];
        let plan = plan(
            board,
            json!([
                {"op": "shape", "ref": "temp", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "shape", "ref": "box", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "update", "id": "box", "x": 400, "backgroundColor": "#ccfbf1"},
                {"op": "update", "id": "box", "y": 300},
                {"op": "delete", "ids": ["temp", "old"]}
            ]),
        )
        .unwrap();
        // Made and deleted in the same batch: never written.
        assert_eq!(plan.upserts.len(), 1);
        let shape = upserted(&plan, &plan.refs["box"]);
        assert_eq!(
            (shape["x"].as_f64(), shape["y"].as_f64()),
            (Some(400.0), Some(300.0))
        );
        assert_eq!(shape["backgroundColor"], "#ccfbf1");
        assert_eq!(plan.deleted, ["old"]);
        // A ref to a deleted element is refused.
        let failure = super::tests::plan(
            vec![],
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "delete", "ids": ["a"]},
                {"op": "update", "id": "a", "x": 5}
            ]),
        )
        .err()
        .unwrap();
        assert_eq!(failure.index, 2);
    }

    #[test]
    fn ids_match_the_single_tools_so_retries_overwrite() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "icon", "icon": "generic/database", "x": 0, "y": 100, "label": "db"}
            ]),
        )
        .unwrap();
        let mut expected = Map::new();
        for (index, id) in [
            plan.results[0]["elementId"].clone(),
            plan.results[1]["elementId"].clone(),
            plan.results[1]["labelId"].clone(),
        ]
        .iter()
        .enumerate()
        {
            assign_mcp_identity(&mut expected, "batch-1", index);
            assert_eq!(&expected["id"], id);
        }
        // Retrying against the saved board keeps IDs and z order.
        let saved = plan.upserts.clone();
        let retry = super::tests::plan(
            saved.clone(),
            json!([
                {"op": "shape", "x": 0, "y": 0, "w": 10, "h": 10},
                {"op": "icon", "icon": "generic/database", "x": 0, "y": 100, "label": "db"}
            ]),
        )
        .unwrap();
        for element in &retry.upserts {
            let before = saved.iter().find(|e| e["id"] == element["id"]).unwrap();
            assert_eq!(before["zIndex"], element["zIndex"]);
        }
    }

    fn of_type<'a>(plan: &'a Plan, kind: &str) -> Vec<&'a Value> {
        plan.upserts.iter().filter(|e| e["type"] == kind).collect()
    }

    #[test]
    fn shapes_carry_a_fitted_label_and_a_grouped_icon() {
        let plan = plan(
            vec![],
            json!([{
                "op": "shape", "ref": "db", "x": 0, "y": 0, "w": 160, "h": 100,
                "label": "Click events store", "icon": "generic/database",
                "fontWeight": "bold"
            }]),
        )
        .unwrap();
        let shape = upserted(&plan, &plan.refs["db"]);
        let label = of_type(&plan, "text")[0];
        let icon = of_type(&plan, "svg")[0];
        assert_eq!(label["containerId"], shape["id"]);
        assert_eq!(label["fontWeight"], "bold");
        assert_eq!(label["verticalAlign"], "bottom");
        assert_eq!(icon["groupId"], shape["groupId"]);
        // Icon above the label, both inside the shape and drawn over it.
        assert!(icon["y"].as_f64().unwrap() < label["y"].as_f64().unwrap());
        assert!(icon["zIndex"].as_i64() > shape["zIndex"].as_i64());
        assert_eq!(plan.results[0]["iconPosition"], "top");
        assert_eq!(plan.results[0]["labelId"], label["id"]);
    }

    #[test]
    fn long_labels_shrink_to_fit_or_grow_the_shape() {
        let text = "Aggregates click events per campaign every minute and writes them out";
        let shrunk = plan(
            vec![],
            json!([{"op": "shape", "x": 0, "y": 0, "w": 140, "h": 80, "label": text}]),
        )
        .unwrap();
        let size = of_type(&shrunk, "text")[0]["fontSize"].as_f64().unwrap();
        assert!((10.0..16.0).contains(&size), "{size}");

        let grown = plan(
            vec![],
            json!([{"op": "shape", "ref": "s", "x": 0, "y": 0, "w": 140, "h": 80, "label": text, "autoSize": true}]),
        )
        .unwrap();
        assert_eq!(of_type(&grown, "text")[0]["fontSize"], json!(16.0));
        let shape = upserted(&grown, &grown.refs["s"]);
        assert!(shape["height"].as_f64().unwrap() > 80.0);
        assert_eq!(shape["x"], json!(0.0));
    }

    #[test]
    fn connectors_route_around_shapes_and_carry_a_label() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 100, "h": 60},
                {"op": "shape", "ref": "wall", "x": 200, "y": -100, "w": 80, "h": 260},
                {"op": "shape", "ref": "b", "x": 400, "y": 0, "w": 100, "h": 60},
                {"op": "connector", "ref": "e", "from": "a", "to": "b",
                 "label": "events", "arrowheads": "both", "dashed": true}
            ]),
        )
        .unwrap();
        let arrow = upserted(&plan, &plan.refs["e"]);
        let (x, y) = (arrow["x"].as_f64().unwrap(), arrow["y"].as_f64().unwrap());
        let points: Vec<(f64, f64)> = arrow["points"]
            .as_array()
            .unwrap()
            .iter()
            .map(|p| (x + p["x"].as_f64().unwrap(), y + p["y"].as_f64().unwrap()))
            .collect();
        assert!(points.len() > 2, "{points:?}");
        let wall = super::super::routing::Rect {
            x: 200.0,
            y: -100.0,
            width: 80.0,
            height: 260.0,
        };
        assert!(
            !super::super::routing::crosses(&points, &wall),
            "{points:?}"
        );
        // Every segment is horizontal or vertical.
        assert!(points
            .windows(2)
            .all(|w| w[0].0 == w[1].0 || w[0].1 == w[1].1));
        assert_eq!(arrow["startArrowhead"], "arrow");
        assert_eq!(arrow["strokeStyle"], "dashed");
        let label = of_type(&plan, "text")[0];
        assert_eq!(label["containerId"], arrow["id"]);
        assert_eq!(label["backgroundColor"], "#ffffff");
        assert!(
            plan.results[3]["warnings"].is_null()
                || plan.results[3]["warnings"].as_array().unwrap().is_empty()
        );
    }

    #[test]
    fn connector_sides_are_honoured() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 100, "h": 60},
                {"op": "shape", "ref": "b", "x": 400, "y": 0, "w": 100, "h": 60},
                {"op": "connector", "ref": "e", "from": "a", "to": "b", "startSide": "bottom", "endSide": "bottom"}
            ]),
        )
        .unwrap();
        let arrow = upserted(&plan, &plan.refs["e"]);
        assert_eq!(arrow["startBinding"]["side"], "s");
        assert_eq!(arrow["endBinding"]["side"], "s");
        assert_eq!(arrow["y"], json!(60.0));
    }

    #[test]
    fn moving_a_shape_moves_its_label_and_icon_and_reroutes_its_arrows() {
        let made = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 120, "h": 80, "label": "A", "icon": "generic/database"},
                {"op": "shape", "ref": "b", "x": 400, "y": 0, "w": 120, "h": 80},
                {"op": "connector", "ref": "e", "from": "a", "to": "b"}
            ]),
        )
        .unwrap();
        let a = made.refs["a"].clone();
        let e = made.refs["e"].clone();
        let board = made.upserts.clone();
        let label_before = of_type(&made, "text")[0]["y"].as_f64().unwrap();
        let icon_before = of_type(&made, "svg")[0]["x"].as_f64().unwrap();
        let moved = plan(
            board,
            json!([{"op": "update", "id": a, "x": 100, "y": 300}]),
        )
        .unwrap();
        let label = of_type(&moved, "text")[0];
        let icon = of_type(&moved, "svg")[0];
        assert_eq!(label["y"].as_f64().unwrap(), label_before + 300.0);
        assert_eq!(icon["x"].as_f64().unwrap(), icon_before + 100.0);
        let arrow = upserted(&moved, &e);
        // Now below and left of b: still bound, starting at a's new box.
        assert_eq!(arrow["startBinding"]["elementId"], json!(a));
        assert!(arrow["y"].as_f64().unwrap() >= 300.0);
    }

    #[test]
    fn labels_can_be_set_restyled_and_removed() {
        let board = vec![existing("box", "rectangle", 0.0, 0.0)];
        let set = plan(
            board.clone(),
            json!([{"op": "update", "id": "box", "label": "Hello", "fontSize": 12}]),
        )
        .unwrap();
        let label = of_type(&set, "text")[0].clone();
        assert_eq!(label["containerId"], "box");
        assert_eq!(label["fontSize"], json!(12.0));
        assert_eq!(set.results[0]["labelId"], label["id"]);

        let mut with_label = board;
        with_label.push(label.clone());
        let removed = plan(
            with_label,
            json!([{"op": "update", "id": "box", "label": ""}]),
        )
        .unwrap();
        assert_eq!(removed.deleted, [label["id"].as_str().unwrap()]);

        let failure = plan(
            vec![existing("box", "rectangle", 0.0, 0.0)],
            json!([{"op": "update", "id": "box", "text": "Hi"}]),
        )
        .err()
        .unwrap();
        assert!(
            failure.error.to_string().contains("label"),
            "{}",
            failure.error
        );
    }

    #[test]
    fn deleting_a_shape_deletes_its_icon() {
        let made = plan(
            vec![],
            json!([{"op": "shape", "ref": "a", "x": 0, "y": 0, "w": 120, "h": 80, "label": "A", "icon": "generic/database"}]),
        )
        .unwrap();
        let a = made.refs["a"].clone();
        let deleted = plan(made.upserts.clone(), json!([{"op": "delete", "ids": [a]}])).unwrap();
        assert_eq!(deleted.deleted.len(), 3);
    }

    /// The ad-click pipeline from the MCP brief, drawn in one batch: every
    /// connector clears every box. Set SKETCHFLOW_PREVIEW to a .png path to
    /// see it.
    #[test]
    fn the_ad_click_design_draws_in_one_batch_without_crossings() {
        let shape = |r: &str, x: i32, y: i32, label: &str, icon: &str| {
            json!({"op": "shape", "ref": r, "x": x, "y": y, "w": 220, "h": 96,
                   "label": label, "icon": icon, "iconPosition": "left",
                   "style": {"backgroundColor": "#ccfbf1", "fillStyle": "solid"}})
        };
        let edge = |from: &str, to: &str, label: &str| json!({"op": "connector", "from": from, "to": to, "label": label});
        let ops = json!([
            {"op": "frame", "ref": "f", "x": -40, "y": -80, "w": 1820, "h": 760, "name": "Ad click aggregation"},
            shape("client", 0, 200, "Ad clients", "generic/smartphone"),
            shape("lb", 300, 200, "Load balancer", "generic/network"),
            shape("ingest", 600, 200, "Click ingest API", "generic/server"),
            shape("kafka", 900, 200, "Kafka: click topic", "generic/layers"),
            shape("flink", 1200, 200, "Flink aggregator", "generic/workflow"),
            shape("redis", 1200, 20, "Redis dedup", "generic/database-zap"),
            shape("olap", 1200, 420, "ClickHouse OLAP", "generic/database"),
            shape("s3", 900, 420, "S3 raw archive", "generic/archive"),
            shape("query", 600, 420, "Query service", "generic/search"),
            shape("dash", 300, 420, "Advertiser dashboard", "generic/layout-dashboard"),
            edge("client", "lb", "HTTPS"),
            edge("lb", "ingest", ""),
            edge("ingest", "kafka", "produce"),
            edge("kafka", "flink", "consume"),
            edge("flink", "redis", "dedup"),
            edge("flink", "olap", "1-min rollups"),
            edge("kafka", "s3", "archive"),
            edge("olap", "query", "SQL"),
            edge("query", "dash", "")
        ]);
        let mut ops = ops.as_array().unwrap().clone();
        for op in &mut ops {
            if op["label"] == "" {
                op.as_object_mut().unwrap().remove("label");
            }
        }
        let plan = plan(vec![], Value::Array(ops)).unwrap();
        let warnings: Vec<_> = plan
            .results
            .iter()
            .filter_map(|r| r["warnings"].as_array())
            .flatten()
            .collect();
        assert!(warnings.is_empty(), "{warnings:?}");

        let view = super::super::render::choose_view(&plan.upserts, None, None, Some(1.0)).unwrap();
        let svg = super::super::render::board_svg(&plan.upserts, &view, &Default::default(), false);
        let png = super::super::render::rasterize(&svg, &view).unwrap();
        assert!(png.starts_with(b"\x89PNG"));
        if let Ok(path) = std::env::var("SKETCHFLOW_PREVIEW") {
            std::fs::write(path, png).unwrap();
        }
    }

    #[test]
    fn deleting_a_shape_deletes_its_bound_label() {
        let shape = existing("box", "rectangle", 0.0, 0.0);
        let mut label = existing("label", "text", 10.0, 10.0);
        label["containerId"] = json!("box");
        let plan = plan(
            vec![shape, label],
            json!([{"op": "delete", "ids": ["box"]}]),
        )
        .unwrap();
        assert_eq!(plan.deleted, ["box", "label"]);
    }

    #[test]
    fn frames_take_in_earlier_elements_and_later_ones_join_them() {
        let plan = plan(
            vec![],
            json!([
                {"op": "shape", "ref": "before", "x": 10, "y": 10, "w": 50, "h": 50},
                {"op": "frame", "ref": "area", "name": "Ingest", "x": 0, "y": 0, "w": 400, "h": 300},
                {"op": "shape", "ref": "after", "x": 200, "y": 100, "w": 50, "h": 50},
                {"op": "group", "ids": ["before", "after"]}
            ]),
        )
        .unwrap();
        let frame = plan.refs["area"].as_str();
        assert_eq!(upserted(&plan, &plan.refs["before"])["frameId"], frame);
        assert_eq!(upserted(&plan, &plan.refs["after"])["frameId"], frame);
        assert_eq!(plan.results[1]["capturedIds"], json!([plan.refs["before"]]));
        let group = plan.results[3]["groupId"].as_str().unwrap();
        assert_eq!(group, groups::group_id("batch-1"));
        assert_eq!(upserted(&plan, &plan.refs["after"])["groupId"], group);
    }

    #[test]
    fn operations_parse_strictly_and_from_strings() {
        let input: ApplyOperationsInput = serde_json::from_value(json!({
            "boardId": "b", "baseRevision": 1, "clientOperationId": "c",
            "ops": "[{\"op\":\"shape\",\"x\":0,\"y\":0,\"width\":5,\"height\":5}]"
        }))
        .unwrap();
        assert!(matches!(input.ops[0], Operation::Shape(_)));
        let unknown = serde_json::from_value::<Vec<Operation>>(
            json!([{"op": "shape", "x": 0, "y": 0, "w": 5, "h": 5, "colour": "red"}]),
        );
        assert!(unknown.is_err());
        let bad_kind = serde_json::from_value::<Vec<Operation>>(json!([{"op": "circle"}]));
        assert!(bad_kind.is_err());
    }

    fn entity_members<'a>(plan: &'a Plan, group: &str) -> Vec<&'a Value> {
        plan.upserts
            .iter()
            .filter(|e| e["groupId"].as_str() == Some(group))
            .collect()
    }

    #[test]
    fn entities_are_the_four_grouped_parts_the_canvas_recognises() {
        let plan = plan(
            vec![],
            json!([{"op": "entity", "ref": "user", "x": 100, "y": 50, "title": "User",
                    "fields": ["id: uuid PK", "- email: text", "created_at"],
                    "style": {"strokeColor": "#1971c2", "backgroundColor": "#e7f5ff"}}]),
        )
        .unwrap();
        let result = &plan.results[0];
        let group = result["groupId"].as_str().unwrap();
        assert_eq!(plan.refs["user"], result["elementId"].as_str().unwrap());
        let members = entity_members(&plan, group);
        assert_eq!(members.len(), 4);
        assert_eq!(plan.upserts.len(), 4);

        let entity_box = upserted(&plan, result["elementId"].as_str().unwrap());
        let title = upserted(&plan, result["titleId"].as_str().unwrap());
        let divider = upserted(&plan, result["dividerId"].as_str().unwrap());
        let fields = upserted(&plan, result["fieldsId"].as_str().unwrap());
        assert_eq!(entity_box["type"], "rectangle");
        assert_eq!(entity_box["backgroundColor"], "#e7f5ff");
        assert_eq!(title["type"], "text");
        assert_eq!(title["fontWeight"], "bold");
        assert_eq!(title["textAlign"], "center");
        assert_eq!(title["strokeColor"], "#1971c2");
        assert!(title.get("containerId").is_none());
        assert_eq!(divider["type"], "line");
        assert_eq!(divider["y"], json!(98.0));
        assert_eq!(divider["width"], entity_box["width"]);
        assert_eq!(divider["points"][1]["x"], entity_box["width"]);
        assert_eq!(fields["text"], "- id: uuid PK\n- email: text\n- created_at");
        assert_eq!(fields["autoResize"], false);
        // The title sits above the divider and the fields below it, which is
        // how the canvas tells them apart.
        assert!(title["y"].as_f64().unwrap() < 98.0);
        assert!(fields["y"].as_f64().unwrap() >= 98.0);
        assert_eq!(fields["x"], json!(116.0));
        assert_eq!(
            fields["width"].as_f64().unwrap(),
            entity_box["width"].as_f64().unwrap() - 32.0
        );
        // Every part passes the editor's schema.
        for member in members {
            crate::editor::schema::element(member, "element").unwrap();
        }
    }

    #[test]
    fn entities_grow_to_fit_their_fields_and_connectors_attach_to_the_box() {
        let fields: Vec<String> = (0..12).map(|i| format!("field_{i}: text")).collect();
        let plan = plan(
            vec![],
            json!([
                {"op": "entity", "ref": "a", "x": 0, "y": 0, "title": "Order", "fields": fields},
                {"op": "entity", "ref": "b", "x": 600, "y": 0, "title": "Customer", "w": 260, "h": 200},
                {"op": "connector", "from": "a", "to": "b", "label": "1..n"}
            ]),
        )
        .unwrap();
        let a = upserted(&plan, &plan.refs["a"]);
        let fields = upserted(&plan, plan.results[0]["fieldsId"].as_str().unwrap());
        let height = a["height"].as_f64().unwrap();
        assert!(height > 160.0, "{height}");
        let bottom = fields["y"].as_f64().unwrap() + fields["height"].as_f64().unwrap();
        assert!(bottom + 8.0 <= height + 0.5);
        let b = upserted(&plan, &plan.refs["b"]);
        assert_eq!(b["width"], json!(260.0));
        assert_eq!(b["height"], json!(200.0));
        let b_fields = upserted(&plan, plan.results[1]["fieldsId"].as_str().unwrap());
        assert_eq!(b_fields["text"], "- id");
        // Two entities in one batch get different groups.
        assert_ne!(plan.results[0]["groupId"], plan.results[1]["groupId"]);
        let arrow = plan.upserts.iter().find(|e| e["type"] == "arrow").unwrap();
        assert_eq!(arrow["startBinding"]["elementId"], plan.refs["a"].as_str());
        assert_eq!(arrow["endBinding"]["elementId"], plan.refs["b"].as_str());
    }

    #[test]
    fn entities_reject_bad_titles_fields_and_sizes() {
        for op in [
            json!({"op": "entity", "x": 0, "y": 0, "title": "  "}),
            json!({"op": "entity", "x": 0, "y": 0, "title": "A\nB"}),
            json!({"op": "entity", "x": 0, "y": 0, "title": "A", "fields": [""]}),
            json!({"op": "entity", "x": 0, "y": 0, "title": "A", "w": 120}),
            json!({"op": "entity", "x": 0, "y": 0, "title": "A", "h": 100}),
        ] {
            assert!(plan(vec![], json!([op])).is_err(), "{op}");
        }
    }
}
