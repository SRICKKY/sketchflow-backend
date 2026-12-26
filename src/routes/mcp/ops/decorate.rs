//! The parts of planning that keep labels, icons and connector routes in
//! step with their shapes: shape labels and icons, connectors with labels
//! and routing, re-laying-out after moves, and the routing pass that runs
//! once every operation in a batch has been applied.

use std::collections::HashSet;

use serde_json::{json, Map, Value};

use super::super::{
    apply_style, base_element, connector_target, icons,
    labels::{self, IconPosition, LabelStyle},
    routing::{self, End, Rect, Route, Side},
    validate_geometry, validate_point, ConnectorKind, PointInput, TextFont, DEFAULT_INK,
    MAX_COORDINATE,
};
use super::{ArrowheadsInput, ConnectorOp, IconPositionInput, Planner, RoutingInput, ShapeDecor};
use crate::error::{AppError, AppResult};

/// How a connector made in this batch should be routed at the end.
#[derive(Debug, Clone)]
pub(super) struct RoutePref {
    pub routing: RoutingInput,
    pub start_side: Option<Side>,
    pub end_side: Option<Side>,
    pub label_position: Option<f64>,
    pub op_index: usize,
}

/// Element kinds a connector should go around.
fn is_obstacle(element: &Value) -> bool {
    matches!(
        element["type"].as_str(),
        Some("rectangle" | "ellipse" | "diamond" | "svg" | "image" | "note" | "embed")
    )
}

/// Whether `panel` holds a connector end: its whole shape, or its point.
fn encloses(panel: &Rect, end: &End) -> bool {
    let inner = match end {
        End::Attached(rect, _) => *rect,
        End::Free((x, y)) => Rect {
            x: *x,
            y: *y,
            width: 0.0,
            height: 0.0,
        },
    };
    inner.x >= panel.x - 0.5
        && inner.y >= panel.y - 0.5
        && inner.right() <= panel.right() + 0.5
        && inner.bottom() <= panel.bottom() + 0.5
}

fn geometry(element: &Value) -> [f64; 5] {
    ["x", "y", "width", "height", "rotation"].map(|k| element[k].as_f64().unwrap_or(0.0))
}

fn valid_hex(value: &str) -> bool {
    icons::valid_colour(value)
}

fn check_size(value: f64, what: &str) -> AppResult<f64> {
    if !value.is_finite() || !(8.0..=200.0).contains(&value) {
        return Err(AppError::BadRequest(format!(
            "{what} must be between 8 and 200."
        )));
    }
    Ok(value)
}

fn check_label(text: &str) -> AppResult<()> {
    if text.chars().count() > labels::MAX_LABEL_CHARS {
        return Err(AppError::BadRequest(format!(
            "Labels can have up to {} characters.",
            labels::MAX_LABEL_CHARS
        )));
    }
    Ok(())
}

fn warning(kind: &str, message: String, ids: &[&str]) -> Value {
    json!({ "kind": kind, "message": message, "elementIds": ids })
}

impl Planner<'_> {
    pub(super) fn geometry_snapshot(
        board: &[Value],
    ) -> std::collections::HashMap<String, [f64; 5]> {
        board
            .iter()
            .filter_map(|e| Some((e["id"].as_str()?.to_owned(), geometry(e))))
            .collect()
    }

    /// Adds a shape's label and icon. Runs after the shape has its ID and
    /// before it is placed; may grow the shape when `autoSize` is set.
    /// Returns the elements to place after the shape and result fields.
    pub(super) fn decorate_shape(
        &mut self,
        shape: &mut Map<String, Value>,
        decor: ShapeDecor,
    ) -> AppResult<(Vec<Map<String, Value>>, Value)> {
        let shape_id = shape["id"].as_str().unwrap_or_default().to_owned();
        let label = decor
            .label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty());
        if let Some(label) = label {
            check_label(label)?;
        }
        let icon =
            match decor.icon.as_deref() {
                Some(id) => Some(icons::ICONS.iter().find(|icon| icon.id == id).ok_or_else(
                    || {
                        AppError::BadRequest(format!(
                            "No icon has the id \"{id}\". Use search_icons to find one."
                        ))
                    },
                )?),
                None => None,
            };
        let position = match (decor.icon_position, label) {
            (Some(IconPositionInput::Center), Some(_)) => {
                return Err(AppError::BadRequest(
                    "iconPosition center leaves no room for a label; use top or left.".into(),
                ))
            }
            (Some(IconPositionInput::Top), _) => IconPosition::Top,
            (Some(IconPositionInput::Left), _) => IconPosition::Left,
            (Some(IconPositionInput::Center), None) => IconPosition::Center,
            (None, Some(_)) => IconPosition::Top,
            (None, None) => IconPosition::Center,
        };
        if icon.is_none() && (decor.icon_position.is_some() || decor.icon_size.is_some()) {
            return Err(AppError::BadRequest(
                "iconPosition and iconSize need an icon.".into(),
            ));
        }
        if label.is_none()
            && (decor.font_size.is_some()
                || decor.min_font_size.is_some()
                || decor.font_family.is_some()
                || decor.font_weight.is_some()
                || decor.text_align.is_some()
                || decor.label_color.is_some()
                || decor.auto_size.is_some())
        {
            return Err(AppError::BadRequest(
                "Label fields (fontSize, minFontSize, fontFamily, fontWeight, textAlign, labelColor, autoSize) need a label.".into(),
            ));
        }
        let width = shape["width"].as_f64().unwrap_or(1.0);
        let height = shape["height"].as_f64().unwrap_or(1.0);
        let icon_size = match decor.icon_size {
            Some(size) if !size.is_finite() || !(12.0..=256.0).contains(&size) => {
                return Err(AppError::BadRequest(
                    "iconSize must be between 12 and 256.".into(),
                ))
            }
            Some(size) => size,
            None => labels::default_icon_size(width, height),
        };

        let mut result = json!({});
        let mut extras = Vec::new();
        let mut label_element = None;
        if let Some(text) = label {
            let style = self.label_style(shape, &decor)?;
            let fitted = labels::fit(
                shape,
                text,
                &style,
                icon.map(|_| (position, icon_size)),
                decor.auto_size.unwrap_or(false),
            );
            let shape_value = Value::Object(shape.clone());
            let z = shape["zIndex"].as_i64().unwrap_or(0) + 2;
            let mut element =
                labels::shape_label(&shape_value, &fitted, &style, icon.map(|_| position), z);
            let label_id = self.identify(&mut element);
            result["labelId"] = json!(label_id);
            result["fontSize"] = json!(fitted.size);
            if fitted.overflow {
                self.warnings.push(warning(
                    "label_overflow",
                    format!(
                        "The label does not fit even at {} px. Make the shape larger, shorten the label or set autoSize.",
                        fitted.size
                    ),
                    &[&shape_id, &label_id],
                ));
            }
            if shape_value["width"].as_f64() != Some(width)
                || shape_value["height"].as_f64() != Some(height)
            {
                result["width"] = shape_value["width"].clone();
                result["height"] = shape_value["height"].clone();
            }
            label_element = Some(element);
        }
        if let Some(icon) = icon {
            let shape_value = Value::Object(shape.clone());
            let (x, y) =
                labels::icon_origin(&shape_value, position, icon_size, label_element.as_ref());
            let z = shape["zIndex"].as_i64().unwrap_or(0) + 1;
            let operation_id = self.operation_id;
            let mut next = self.next_identity;
            let mut elements =
                icons::icon_elements(icon, x, y, icon_size, None, None, z, &mut |e| {
                    super::assign_mcp_identity(e, operation_id, next);
                    next += 1;
                });
            self.next_identity = next;
            let mut element = elements.remove(0);
            // Group the icon with its shape, so the editor selects, moves
            // and deletes them together.
            let group = shape["groupId"]
                .as_str()
                .filter(|g| !g.is_empty())
                .map(str::to_owned)
                .unwrap_or_else(|| labels::icon_group_id(&shape_id));
            shape.insert("groupId".into(), json!(group));
            element.insert("groupId".into(), json!(group));
            result["iconId"] = element["id"].clone();
            result["iconPosition"] = json!(position.as_str());
            extras.push(element);
        }
        // The label goes on top of the icon and shape.
        if let Some(mut element) = label_element {
            let z = shape["zIndex"].as_i64().unwrap_or(0) + 2;
            element.insert("zIndex".into(), json!(z));
            extras.push(element);
        }
        self.z_index = self.z_index.max(shape["zIndex"].as_i64().unwrap_or(0) + 3);
        Ok((extras, result))
    }

    fn label_style(&self, shape: &Map<String, Value>, decor: &ShapeDecor) -> AppResult<LabelStyle> {
        let max_size = check_size(
            decor.font_size.unwrap_or(labels::DEFAULT_LABEL_SIZE),
            "fontSize",
        )?;
        let min_size = check_size(
            decor
                .min_font_size
                .unwrap_or(labels::DEFAULT_MIN_LABEL_SIZE)
                .min(max_size),
            "minFontSize",
        )?;
        let color = match decor.label_color.as_deref() {
            Some(color) if !valid_hex(color) => {
                return Err(AppError::BadRequest(
                    "labelColor must be a hex colour such as \"#1e1e1e\".".into(),
                ))
            }
            Some(color) => color.to_owned(),
            None => shape
                .get("strokeColor")
                .and_then(Value::as_str)
                .unwrap_or(DEFAULT_INK)
                .to_owned(),
        };
        Ok(LabelStyle {
            family: decor.font_family.map_or("sans", |f| f.as_str()).to_owned(),
            bold: decor.font_weight.is_some_and(|w| w.as_str() == "bold"),
            italic: false,
            align: decor.text_align.map_or("center", |a| a.as_str()).to_owned(),
            color,
            max_size,
            min_size,
        })
    }

    /// A connector: placed straight for now, routed once the whole batch is
    /// in (so it can avoid shapes drawn after it).
    pub(super) fn connector(&mut self, op: ConnectorOp) -> AppResult<Value> {
        let start_id = op.from.as_deref().map(|id| self.resolve(id)).transpose()?;
        let end_id = op.to.as_deref().map(|id| self.resolve(id)).transpose()?;
        let start_box = connector_target(&self.board, start_id.as_deref())?;
        let end_box = connector_target(&self.board, end_id.as_deref())?;
        let kind = op.kind.unwrap_or(ConnectorKind::Arrow);
        let is_arrow = matches!(kind, ConnectorKind::Arrow);
        let routing = op.routing.unwrap_or(if is_arrow {
            RoutingInput::Orthogonal
        } else {
            RoutingInput::Straight
        });
        let start_side = op.start_side.and_then(|s| s.side());
        let end_side = op.end_side.and_then(|s| s.side());
        if (op.start_side.is_some() && start_id.is_none())
            || (op.end_side.is_some() && end_id.is_none())
        {
            return Err(AppError::BadRequest(
                "startSide and endSide need the connector to be attached with from and to.".into(),
            ));
        }
        if !is_arrow {
            if op.label.is_some() {
                return Err(AppError::BadRequest(
                    "Only arrows can carry a label; use kind arrow with arrowheads none for a plain labelled line.".into(),
                ));
            }
            if !matches!(op.arrowheads, None | Some(ArrowheadsInput::None)) {
                return Err(AppError::BadRequest(
                    "Lines have no arrowheads; use kind arrow.".into(),
                ));
            }
        }
        if let Some(position) = op.label_position {
            if !position.is_finite() || !(0.0..=1.0).contains(&position) {
                return Err(AppError::BadRequest(
                    "labelPosition must be between 0 and 1.".into(),
                ));
            }
        }
        let end_of = |given: Option<PointInput>,
                      target: Option<super::super::ConnectorTarget>,
                      side: Option<Side>,
                      which: &str|
         -> AppResult<End> {
            match (target, given) {
                (Some(t), _) => Ok(End::Attached(
                    Rect {
                        x: t.x,
                        y: t.y,
                        width: t.width,
                        height: t.height,
                    },
                    side,
                )),
                (None, Some(point)) => {
                    validate_point(&point)?;
                    Ok(End::Free((point.x, point.y)))
                }
                (None, None) => Err(AppError::BadRequest(format!(
                    "Give the connector's {which} point or the element it attaches to."
                ))),
            }
        };
        let start = end_of(op.start, start_box, start_side, "start")?;
        let end = end_of(op.end, end_box, end_side, "end")?;
        let route = routing::straight(start, end);

        let z = self.take_z();
        let mut element = base_element(
            if is_arrow { "arrow" } else { "line" },
            0.0,
            0.0,
            1.0,
            1.0,
            z,
        );
        let id = self.identify(&mut element);
        apply_style(&mut element, op.style);
        if op.dashed == Some(true) {
            element.insert("strokeStyle".into(), json!("dashed"));
        } else if op.dashed == Some(false) {
            element.insert("strokeStyle".into(), json!("solid"));
        }
        if is_arrow {
            let head = op.arrowhead_style.map_or("arrow", |style| style.as_str());
            let (start_head, end_head) = match op.arrowheads.unwrap_or(ArrowheadsInput::End) {
                ArrowheadsInput::None => ("none", "none"),
                ArrowheadsInput::Start => (head, "none"),
                ArrowheadsInput::End => ("none", head),
                ArrowheadsInput::Both => (head, head),
            };
            element.insert("startArrowhead".into(), json!(start_head));
            element.insert("endArrowhead".into(), json!(end_head));
            let (arrow_type, route_kind) = match routing {
                RoutingInput::Orthogonal => ("elbow", "elbow"),
                RoutingInput::Curved => ("round", "straight"),
                RoutingInput::Straight => ("sharp", "straight"),
            };
            element.insert("arrowType".into(), json!(arrow_type));
            element.insert("routing".into(), json!(route_kind));
            element.insert("startBinding".into(), Value::Null);
            element.insert("endBinding".into(), Value::Null);
            if let Some(id) = &start_id {
                element.insert(
                    "startBinding".into(),
                    json!({"elementId": id, "focus": 0.5, "side": "e"}),
                );
            }
            if let Some(id) = &end_id {
                element.insert(
                    "endBinding".into(),
                    json!({"elementId": id, "focus": 0.5, "side": "w"}),
                );
            }
        }
        apply_route(&mut element, &route)?;
        let label_text = op.label.as_deref().map(str::trim).filter(|l| !l.is_empty());
        let mut label_element = None;
        if let Some(text) = label_text {
            check_label(text)?;
            let mut label = base_element("text", 0.0, 0.0, 10.0, 10.0, z + 1);
            label.insert("text".into(), json!(text));
            let size = op.font_size.unwrap_or(labels::DEFAULT_CONNECTOR_LABEL_SIZE);
            if !size.is_finite() || !(8.0..=200.0).contains(&size) {
                return Err(AppError::BadRequest(
                    "fontSize must be between 8 and 200.".into(),
                ));
            }
            label.insert("fontSize".into(), json!(size));
            label.insert("fontFamily".into(), json!("sans"));
            label.insert("fontWeight".into(), json!("normal"));
            label.insert("fontStyle".into(), json!("normal"));
            label.insert("textAlign".into(), json!("center"));
            label.insert("verticalAlign".into(), json!("middle"));
            label.insert("strokeColor".into(), element["strokeColor"].clone());
            label.insert(
                "backgroundColor".into(),
                json!(labels::CONNECTOR_LABEL_BACKGROUND),
            );
            label.insert("fillStyle".into(), json!("solid"));
            label.insert("containerId".into(), json!(id));
            label_element = Some(label);
        }
        self.place(element);
        let mut result = json!({ "elementId": id });
        if let Some(mut label) = label_element {
            self.z_index += 1;
            let label_id = self.identify(&mut label);
            result["labelId"] = json!(label_id);
            self.place(label);
        }
        self.route_prefs.insert(
            id,
            RoutePref {
                routing,
                start_side,
                end_side,
                label_position: op.label_position,
                op_index: self.current,
            },
        );
        Ok(result)
    }

    /// After a container moves or resizes: its label follows the editor's
    /// layout, and a shape's icon keeps its place in the shape.
    pub(super) fn sync_dependents(&mut self, before: &Value) {
        let Some(id) = before["id"].as_str().map(str::to_owned) else {
            return;
        };
        let Some(after) = self.get(&id).cloned() else {
            return;
        };
        if geometry(before) == geometry(&after) || !labels::is_label_container(&after) {
            return;
        }
        let label = labels::bound_label(&self.board, &id).cloned();
        if let Some(Value::Object(mut label)) = label.clone() {
            if after["type"] != "arrow" {
                labels::layout_bound_text(&after, &mut label, None);
                self.upsert(Value::Object(label));
            }
        }
        if labels::is_shape(&after) {
            if let Some(icon) = labels::shape_icon(&self.board, before).cloned() {
                let position = labels::infer_icon_position(before, &icon, label.is_some());
                let size = icon["width"].as_f64().unwrap_or(32.0);
                let current_label = labels::bound_label(&self.board, &id)
                    .and_then(Value::as_object)
                    .cloned();
                let (x, y) = labels::icon_origin(&after, position, size, current_label.as_ref());
                let mut icon = icon;
                icon["x"] = json!(x);
                icon["y"] = json!(y);
                self.upsert(icon);
            }
        }
    }

    /// Sets, replaces or (with "") removes a container's label, and applies
    /// font fields to it.
    pub(super) fn set_label(
        &mut self,
        container_id: &str,
        text: Option<String>,
        font: Option<TextFont>,
    ) -> AppResult<Option<String>> {
        let container = self
            .get(container_id)
            .cloned()
            .expect("resolved elements exist");
        if !labels::is_label_container(&container) {
            return Err(AppError::BadRequest(
                "Only shapes, arrows and icons have labels.".into(),
            ));
        }
        let existing = labels::bound_label(&self.board, container_id).cloned();
        let text = match text.as_deref().map(str::trim) {
            Some("") => {
                if let Some(id) = existing.as_ref().and_then(|l| l["id"].as_str()) {
                    let id = id.to_owned();
                    self.remove(&id);
                }
                return Ok(None);
            }
            Some(text) => {
                check_label(text)?;
                text.to_owned()
            }
            None => match &existing {
                Some(label) => label["text"].as_str().unwrap_or("").to_owned(),
                None => {
                    return Err(AppError::BadRequest(
                        "This element has no label to style; give label too.".into(),
                    ))
                }
            },
        };
        let mut label = match existing.clone() {
            Some(Value::Object(label)) => label,
            _ => {
                let z = self.take_z();
                let mut label = base_element("text", 0.0, 0.0, 10.0, 10.0, z);
                self.identify(&mut label);
                label.insert("fontFamily".into(), json!("sans"));
                label.insert("fontWeight".into(), json!("normal"));
                label.insert("fontStyle".into(), json!("normal"));
                label.insert("textAlign".into(), json!("center"));
                label.insert("verticalAlign".into(), json!("middle"));
                label.insert("strokeColor".into(), container["strokeColor"].clone());
                label.insert("containerId".into(), json!(container_id));
                let size = if container["type"] == "arrow" {
                    label.insert(
                        "backgroundColor".into(),
                        json!(labels::CONNECTOR_LABEL_BACKGROUND),
                    );
                    label.insert("fillStyle".into(), json!("solid"));
                    labels::DEFAULT_CONNECTOR_LABEL_SIZE
                } else if container["type"] == "svg" {
                    14.0
                } else {
                    labels::DEFAULT_LABEL_SIZE
                };
                label.insert("fontSize".into(), json!(size));
                label
            }
        };
        if let Some(font) = &font {
            font.apply(&mut label)?;
        }
        let label_id = label["id"].as_str().unwrap_or_default().to_owned();
        if labels::is_shape(&container) {
            // Refit to the shape, the current size being the largest.
            let icon = labels::shape_icon(&self.board, &container).cloned();
            let position = icon.as_ref().map(|icon| {
                (
                    labels::infer_icon_position(&container, icon, true),
                    icon["width"].as_f64().unwrap_or(32.0),
                )
            });
            let style = LabelStyle {
                family: label["fontFamily"].as_str().unwrap_or("sans").to_owned(),
                bold: label["fontWeight"] == "bold",
                italic: label["fontStyle"] == "italic",
                align: label["textAlign"].as_str().unwrap_or("center").to_owned(),
                color: label["strokeColor"]
                    .as_str()
                    .unwrap_or(DEFAULT_INK)
                    .to_owned(),
                max_size: label["fontSize"]
                    .as_f64()
                    .unwrap_or(labels::DEFAULT_LABEL_SIZE),
                min_size: labels::DEFAULT_MIN_LABEL_SIZE
                    .min(label["fontSize"].as_f64().unwrap_or(16.0)),
            };
            let mut shape = container.as_object().cloned().unwrap_or_default();
            let fitted = labels::fit(&mut shape, &text, &style, position, false);
            if fitted.overflow {
                self.warnings.push(warning(
                    "label_overflow",
                    format!("The label does not fit even at {} px.", fitted.size),
                    &[container_id, &label_id],
                ));
            }
            label.insert("text".into(), json!(fitted.text));
            label.insert("fontSize".into(), json!(fitted.size));
            if let Some((IconPosition::Top, _)) = position {
                label.insert("verticalAlign".into(), json!("bottom"));
            }
        } else {
            label.insert("text".into(), json!(text));
        }
        labels::layout_bound_text(&container, &mut label, None);
        if existing.is_some() {
            self.upsert(Value::Object(label));
        } else {
            self.place(label);
        }
        Ok(Some(label_id))
    }

    /// Routes connectors made in this batch, and re-routes arrows attached to
    /// anything that moved, now that every shape is in place.
    pub(super) fn finish_routes(&mut self) -> Result<(), super::OpFailure> {
        let changed: HashSet<String> = self
            .board
            .iter()
            .filter_map(|e| {
                let id = e["id"].as_str()?;
                let moved = self
                    .original_geometry
                    .get(id)
                    .is_none_or(|before| *before != geometry(e));
                moved.then(|| id.to_owned())
            })
            .collect();
        let connectors: Vec<String> = self
            .board
            .iter()
            .filter(|e| matches!(e["type"].as_str(), Some("arrow" | "line")))
            .filter(|e| {
                let id = e["id"].as_str().unwrap_or_default();
                self.route_prefs.contains_key(id)
                    || ["startBinding", "endBinding"].iter().any(|key| {
                        e[key]["elementId"]
                            .as_str()
                            .is_some_and(|b| changed.contains(b))
                    })
            })
            .filter_map(|e| e["id"].as_str().map(str::to_owned))
            .collect();
        for id in connectors {
            if let Err(error) = self.route_connector(&id) {
                let index = self
                    .route_prefs
                    .get(&id)
                    .map_or(self.current, |p| p.op_index);
                return Err(super::OpFailure {
                    index,
                    op: "connector",
                    error,
                });
            }
        }
        Ok(())
    }

    fn route_connector(&mut self, id: &str) -> AppResult<()> {
        let Some(Value::Object(mut arrow)) = self.get(id).cloned() else {
            return Ok(());
        };
        let value = Value::Object(arrow.clone());
        let points = labels::arrow_points(&value);
        let (Some(&first), Some(&last)) = (points.first(), points.last()) else {
            return Ok(());
        };
        let pref = self.route_prefs.get(id).cloned();
        let binding_box = |key: &str| -> Option<(String, Rect)> {
            let target = value[key]["elementId"].as_str()?;
            let element = self.get(target)?;
            Some((target.to_owned(), labels::rect_of(element)))
        };
        let start_bound = binding_box("startBinding");
        let end_bound = binding_box("endBinding");
        let stored_side = |key: &str| value[key]["side"].as_str().and_then(Side::parse);
        let (start_side, end_side) = match &pref {
            Some(pref) => (pref.start_side, pref.end_side),
            None => (stored_side("startBinding"), stored_side("endBinding")),
        };
        let start = match &start_bound {
            Some((_, rect)) => End::Attached(*rect, start_side),
            None => End::Free(first),
        };
        let end = match &end_bound {
            Some((_, rect)) => End::Attached(*rect, end_side),
            None => End::Free(last),
        };
        let manual = value["manualRoute"].as_bool() == Some(true);
        let routing = match &pref {
            Some(pref) => pref.routing,
            None if value["type"] == "line" => RoutingInput::Straight,
            None => match value["arrowType"].as_str() {
                Some("elbow") => RoutingInput::Orthogonal,
                _ if value["routing"] == "elbow" => RoutingInput::Orthogonal,
                _ => RoutingInput::Straight,
            },
        };
        let attached: Vec<Rect> = [&start_bound, &end_bound]
            .into_iter()
            .flatten()
            .map(|(_, rect)| *rect)
            .collect();
        let bound_ids: Vec<&str> = [&start_bound, &end_bound]
            .into_iter()
            .flatten()
            .map(|(id, _)| id.as_str())
            .collect();
        let obstacles: Vec<(String, Rect)> = self
            .board
            .iter()
            .filter(|e| is_obstacle(e))
            .filter(|e| !e["id"].as_str().is_some_and(|i| bound_ids.contains(&i)))
            .map(|e| {
                (
                    e["id"].as_str().unwrap_or_default().to_owned(),
                    labels::rect_of(e),
                )
            })
            // Icons inside an attached shape are part of it.
            .filter(|(_, r)| {
                !attached.iter().any(|a| {
                    r.x >= a.x - 0.5
                        && r.y >= a.y - 0.5
                        && r.right() <= a.right() + 0.5
                        && r.bottom() <= a.bottom() + 0.5
                })
            })
            // A background panel holding either end is not in the way: the
            // connector runs on top of it, or has to enter it to reach a
            // shape inside.
            .filter(|(_, r)| !(encloses(r, &start) || encloses(r, &end)))
            .collect();
        let rects: Vec<Rect> = obstacles.iter().map(|(_, r)| *r).collect();

        let route = if pref.is_none() && (manual || routing != RoutingInput::Orthogonal) {
            // Arrows the editor drew keep their bends; only the ends move,
            // as the editor does when a shape moves.
            let moved = routing::straight(start, end);
            let mut kept = points.clone();
            kept[0] = moved.points[0];
            let n = kept.len();
            kept[n - 1] = moved.points[1];
            Route {
                points: kept,
                start_side: moved.start_side,
                end_side: moved.end_side,
            }
        } else {
            match routing {
                RoutingInput::Straight => routing::straight(start, end),
                _ => routing::orthogonal(start, end, &rects),
            }
        };
        apply_route(&mut arrow, &route)?;
        for (key, side) in [
            ("startBinding", route.start_side),
            ("endBinding", route.end_side),
        ] {
            if let (Some(side), Some(binding)) =
                (side, arrow.get_mut(key).and_then(Value::as_object_mut))
            {
                binding.insert("side".into(), json!(side.binding()));
            }
        }
        let crossed: Vec<&str> = obstacles
            .iter()
            .filter(|(_, rect)| routing::crosses(&route.points, rect))
            .map(|(id, _)| id.as_str())
            .collect();
        if !crossed.is_empty() {
            let index = pref.as_ref().map_or(self.current, |p| p.op_index);
            let mut ids = vec![id];
            ids.extend(crossed.iter().copied());
            self.late_warnings.push((
                index,
                warning(
                    "connector_crosses_shape",
                    format!(
                        "The connector passes through {} element(s) it does not attach to. Move the shapes apart or pick other sides.",
                        crossed.len()
                    ),
                    &ids,
                ),
            ));
        }
        let arrow = Value::Object(arrow);
        if let Some(Value::Object(mut label)) = labels::bound_label(&self.board, id).cloned() {
            let anchor = pref
                .as_ref()
                .and_then(|p| p.label_position)
                .map(|t| routing::point_along(&route.points, t));
            labels::layout_bound_text(&arrow, &mut label, anchor);
            self.upsert(Value::Object(label));
        }
        self.upsert(arrow);
        Ok(())
    }
}

/// Writes a route into an arrow or line: the first point is the element's
/// origin, as the editor stores routed arrows.
fn apply_route(element: &mut Map<String, Value>, route: &Route) -> AppResult<()> {
    let (x0, y0) = route.points[0];
    let min_x = route
        .points
        .iter()
        .map(|p| p.0)
        .fold(f64::INFINITY, f64::min);
    let max_x = route
        .points
        .iter()
        .map(|p| p.0)
        .fold(f64::NEG_INFINITY, f64::max);
    let min_y = route
        .points
        .iter()
        .map(|p| p.1)
        .fold(f64::INFINITY, f64::min);
    let max_y = route
        .points
        .iter()
        .map(|p| p.1)
        .fold(f64::NEG_INFINITY, f64::max);
    validate_geometry(min_x, min_y, max_x - min_x, max_y - min_y)?;
    if max_x.abs() > MAX_COORDINATE || max_y.abs() > MAX_COORDINATE {
        return Err(AppError::BadRequest(
            "Canvas coordinates must be finite and within +/-1000000.".into(),
        ));
    }
    element.insert("x".into(), json!(x0));
    element.insert("y".into(), json!(y0));
    element.insert(
        "points".into(),
        Value::Array(
            route
                .points
                .iter()
                .map(|(x, y)| json!({"x": x - x0, "y": y - y0}))
                .collect(),
        ),
    );
    element.insert("width".into(), json!((max_x - min_x).max(1.0)));
    element.insert("height".into(), json!((max_y - min_y).max(1.0)));
    Ok(())
}
