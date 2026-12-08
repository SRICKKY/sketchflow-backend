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
    apply_mcp_batch, apply_style, assign_mcp_identity, base_element, connector_target,
    fit_text_box, frames, groups, icons, image, lenient_f64, next_z_index, set_optional,
    set_optional_string, validate_coordinate, validate_geometry, validate_point, ConnectorKind,
    ElementStyle, FontFamily, FontStyle, FontWeight, McpPrincipal, PointInput, ShapeKind,
    TextAlign, TextFont, UpdateElementInput, MAX_COORDINATE, MCP_WRITE_SCOPE,
};
use crate::{
    authz::{self, BoardRole},
    editor::store,
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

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
        })
    }

    pub(super) fn with_images(mut self, images: HashMap<usize, ResolvedImage>) -> Self {
        self.images = images;
        self
    }

    /// Applies every operation, stopping at the first failure.
    pub(super) fn run(mut self, ops: Vec<Operation>) -> Result<Plan, OpFailure> {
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
            results.push(result);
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

    fn shape(&mut self, op: ShapeOp) -> AppResult<Value> {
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
        apply_style(&mut element, op.style);
        self.place(element);
        Ok(json!({ "elementId": id }))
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

    fn connector(&mut self, op: ConnectorOp) -> AppResult<Value> {
        let start_id = op.from.as_deref().map(|id| self.resolve(id)).transpose()?;
        let end_id = op.to.as_deref().map(|id| self.resolve(id)).transpose()?;
        let start_box = connector_target(&self.board, start_id.as_deref())?;
        let end_box = connector_target(&self.board, end_id.as_deref())?;
        let point = |given: Option<PointInput>,
                     target: Option<super::ConnectorTarget>,
                     which: &str| {
            match (given, target) {
                (Some(point), _) => {
                    validate_point(&point)?;
                    Ok(point)
                }
                (None, Some(target)) => {
                    let (x, y) = target.center();
                    Ok(PointInput { x, y })
                }
                (None, None) => Err(AppError::BadRequest(format!(
                    "Give the connector's {which} point or the element it attaches to."
                ))),
            }
        };
        let mut start = point(op.start, start_box, "start")?;
        let mut end = point(op.end, end_box, "end")?;
        // Each bound end faces the other end: its shape's centre, or its point.
        let start_toward = end_box.map_or((end.x, end.y), |b| b.center());
        let end_toward = start_box.map_or((start.x, start.y), |b| b.center());
        let start_side = start_box.map(|b| {
            let (side, (x, y)) = b.attach_toward(start_toward);
            start = PointInput { x, y };
            side
        });
        let end_side = end_box.map(|b| {
            let (side, (x, y)) = b.attach_toward(end_toward);
            end = PointInput { x, y };
            side
        });
        let kind = match op.kind.unwrap_or(ConnectorKind::Arrow) {
            ConnectorKind::Line => "line",
            ConnectorKind::Arrow => "arrow",
        };
        let x = start.x.min(end.x);
        let y = start.y.min(end.y);
        let width = (end.x - start.x).abs().max(1.0);
        let height = (end.y - start.y).abs().max(1.0);
        validate_geometry(x, y, width, height)?;
        let z = self.take_z();
        let mut element = base_element(kind, x, y, width, height, z);
        let id = self.identify(&mut element);
        let start_point = json!({"x": start.x - x, "y": start.y - y});
        let end_point = json!({"x": end.x - x, "y": end.y - y});
        element.insert("points".into(), json!([start_point, end_point]));
        if kind == "arrow" {
            element.insert("startArrowhead".into(), json!("none"));
            element.insert("endArrowhead".into(), json!("arrow"));
            let binding = |id: &Option<String>, side: Option<&str>| match (id, side) {
                (Some(id), Some(side)) => json!({"elementId": id, "focus": 0.5, "side": side}),
                _ => Value::Null,
            };
            element.insert("startBinding".into(), binding(&start_id, start_side));
            element.insert("endBinding".into(), binding(&end_id, end_side));
            element.insert("arrowType".into(), json!("elbow"));
            element.insert("routing".into(), json!("elbow"));
        }
        apply_style(&mut element, op.style);
        self.place(element);
        Ok(json!({ "elementId": id }))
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
        frame.insert("backgroundColor".into(), json!(frames::FRAME_FILL));
        frame.insert("strokeColor".into(), json!(frames::FRAME_STROKE));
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
            && update.text.is_none()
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
        let kind = element.get("type").and_then(Value::as_str).unwrap_or("");
        let is_text = matches!(kind, "text" | "note");
        let text_changed = update.text.is_some();
        if let Some(text) = update.text {
            if !is_text {
                return Err(AppError::BadRequest(
                    "Only text and note elements can have their text changed.".into(),
                ));
            }
            if text.chars().count() > 20_000 {
                return Err(AppError::BadRequest(
                    "Text must contain at most 20000 characters.".into(),
                ));
            }
            element.insert("text".into(), json!(text));
        }
        if !font.is_empty() {
            if !is_text {
                return Err(AppError::BadRequest(
                    "Font fields apply only to text and note elements.".into(),
                ));
            }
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
        let mut updates = vec![Value::Object(element)];
        let moved_ids: HashSet<String> = moved.then(|| id.clone()).into_iter().collect();
        frames::apply_moves(&self.board, &mut updates, &moved_ids)?;
        for element in updates {
            self.upsert(element);
        }
        Ok(json!({ "elementId": id }))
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
        // The first group keeps the single-tool ID, so retries match.
        let group_id = match self.groups_made {
            0 => groups::group_id(self.operation_id),
            n => groups::group_id(&format!("{}:{n}", self.operation_id)),
        };
        self.groups_made += 1;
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
    let access =
        authz::require_board_role(&app.db, board_id, &principal.user_id, BoardRole::Editor).await?;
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
}
