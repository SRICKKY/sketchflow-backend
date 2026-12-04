//! Frames: named regions that own the elements inside them. Mirrors the
//! editor (`features/canvas/engine/frames.ts`): a new frame takes in the
//! elements that lie fully inside it, a new or moved element joins the
//! innermost frame under its centre, moving a frame carries its children, and
//! deleting a frame releases them. Agents never change locked elements, so
//! those are left out of capture and release, and a frame with locked
//! children cannot be moved.

use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{
    apply_mcp_batch, assign_mcp_identity, base_element, next_z_index, preserved_z_index,
    require_mcp_write_access, validate_geometry, McpPrincipal,
};
use crate::{
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

/// Editor defaults for a new frame (`FRAME_DEFAULT_FILL` / `_STROKE`).
const FRAME_FILL: &str = "rgba(15, 118, 110, 0.08)";
const FRAME_STROKE: &str = "#0f766e";
const MIN_FRAME_SIZE: f64 = 20.0;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct CreateFrameInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    #[schemars(description = "Frame label, 1-80 characters. Defaults to \"Frame N\".")]
    name: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    y: f64,
    #[schemars(description = "Width, at least 20.")]
    width: f64,
    #[schemars(description = "Height, at least 20.")]
    height: f64,
}

pub(super) async fn create_frame(
    app: &AppState,
    principal: &McpPrincipal,
    input: CreateFrameInput,
) -> AppResult<Value> {
    require_mcp_write_access(app, principal, &input.board_id).await?;
    validate_geometry(input.x, input.y, input.width, input.height)?;
    if input.width < MIN_FRAME_SIZE || input.height < MIN_FRAME_SIZE {
        return Err(AppError::BadRequest(format!(
            "Frames must be at least {MIN_FRAME_SIZE}x{MIN_FRAME_SIZE}."
        )));
    }
    let snapshot = collaboration::load_snapshot(app, &input.board_id).await?;
    let name = match input.name.as_deref().map(str::trim) {
        Some(name) if name.is_empty() || name.chars().count() > 80 => {
            return Err(AppError::BadRequest(
                "Frame names must contain 1 to 80 characters.".into(),
            ));
        }
        Some(name) => name.to_owned(),
        None => next_frame_name(&snapshot.elements),
    };

    let mut frame = base_element(
        "frame",
        input.x,
        input.y,
        input.width,
        input.height,
        next_z_index(&snapshot.elements),
    );
    assign_mcp_identity(&mut frame, &input.client_operation_id, 0);
    if let Some(z_index) = preserved_z_index(&snapshot.elements, &frame) {
        frame.insert("zIndex".into(), json!(z_index));
    }
    frame.insert("name".into(), json!(name));
    frame.insert("backgroundColor".into(), json!(FRAME_FILL));
    frame.insert("strokeColor".into(), json!(FRAME_STROKE));
    frame.insert("strokeWidth".into(), json!(1.5));
    frame.insert("fillStyle".into(), json!("solid"));
    let frame_id = frame["id"].as_str().unwrap_or_default().to_owned();

    let frame_box = Bounds {
        x: input.x,
        y: input.y,
        width: input.width,
        height: input.height,
    };
    let captured: Vec<Value> = snapshot
        .elements
        .iter()
        .filter(|element| {
            !is_frame(element)
                && !is_locked(element)
                && element["id"].as_str() != Some(frame_id.as_str())
                && frame_box.contains(&bounds(element))
        })
        .map(|element| {
            let mut child = element.clone();
            child["frameId"] = json!(frame_id);
            child
        })
        .collect();
    let captured_ids: Vec<Value> = captured.iter().map(|child| child["id"].clone()).collect();
    let mut upserts = vec![Value::Object(frame)];
    upserts.extend(captured);
    let mut result = apply_mcp_batch(
        app,
        principal,
        &input.board_id,
        "create_frame",
        &input.client_operation_id,
        input.base_revision,
        upserts,
        Vec::new(),
    )
    .await?;
    result["frameId"] = json!(frame_id);
    result["name"] = json!(name);
    result["capturedIds"] = Value::Array(captured_ids);
    Ok(result)
}

/// "Frame N" one past the highest numbered frame, as the editor names them.
fn next_frame_name(elements: &[Value]) -> String {
    let highest = elements
        .iter()
        .filter(|element| is_frame(element))
        .filter_map(|frame| {
            let name = frame["name"].as_str()?.trim();
            let (word, number) = name.split_once(char::is_whitespace)?;
            if !word.eq_ignore_ascii_case("frame") {
                return None;
            }
            number.trim().parse::<u64>().ok()
        })
        .max()
        .unwrap_or(0);
    format!("Frame {}", highest + 1)
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct Bounds {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Bounds {
    fn contains(&self, other: &Bounds) -> bool {
        other.x >= self.x
            && other.y >= self.y
            && other.x + other.width <= self.x + self.width
            && other.y + other.height <= self.y + self.height
    }

    fn contains_point(&self, x: f64, y: f64) -> bool {
        x >= self.x && y >= self.y && x <= self.x + self.width && y <= self.y + self.height
    }

    fn center(&self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }
}

fn number(element: &Value, key: &str) -> f64 {
    element[key].as_f64().unwrap_or(0.0)
}

/// Axis-aligned box of an element, including its rotation about the centre.
fn bounds(element: &Value) -> Bounds {
    let (x, y) = (number(element, "x"), number(element, "y"));
    let (width, height) = (number(element, "width"), number(element, "height"));
    let rotation = number(element, "rotation");
    if rotation == 0.0 {
        return Bounds {
            x,
            y,
            width,
            height,
        };
    }
    let (sin, cos) = rotation.sin_cos();
    let rotated_width = (width * cos).abs() + (height * sin).abs();
    let rotated_height = (width * sin).abs() + (height * cos).abs();
    Bounds {
        x: x + (width - rotated_width) / 2.0,
        y: y + (height - rotated_height) / 2.0,
        width: rotated_width,
        height: rotated_height,
    }
}

fn is_frame(element: &Value) -> bool {
    element["type"] == "frame"
}

fn is_locked(element: &Value) -> bool {
    element["locked"].as_bool() == Some(true)
}

/// The frames on a board, for attaching elements to them.
pub(super) struct Frames(Vec<(String, Bounds)>);

impl Frames {
    pub(super) fn of<'a>(elements: impl IntoIterator<Item = &'a Value>) -> Self {
        Self(
            elements
                .into_iter()
                .filter(|element| is_frame(element))
                .filter_map(|frame| Some((frame["id"].as_str()?.to_owned(), bounds(frame))))
                .collect(),
        )
    }

    /// Sets `frameId` to the innermost frame under the element's centre, or
    /// null. Frames themselves are never nested.
    pub(super) fn attach(&self, element: &mut Map<String, Value>) {
        let value = Value::Object(std::mem::take(element));
        let frame_id = if is_frame(&value) {
            None
        } else {
            let (x, y) = bounds(&value).center();
            self.0
                .iter()
                .filter(|(id, frame)| {
                    frame.contains_point(x, y) && value["id"].as_str() != Some(id.as_str())
                })
                .min_by(|(_, a), (_, b)| (a.width * a.height).total_cmp(&(b.width * b.height)))
                .map(|(id, _)| id.clone())
        };
        let Value::Object(mut restored) = value else {
            unreachable!("an object was taken")
        };
        restored.insert("frameId".into(), json!(frame_id));
        *element = restored;
    }
}

/// Attaches newly drawn elements to the frames already on the board.
pub(super) fn attach_new(board: &[Value], elements: &mut [Value]) {
    let frames = Frames::of(board);
    for element in elements {
        if let Value::Object(element) = element {
            frames.attach(element);
        }
    }
}

/// Finishes `update_elements`: each moved frame carries its children along,
/// then each moved element joins the frame it now sits in.
pub(super) fn apply_moves(
    board: &[Value],
    updates: &mut Vec<Value>,
    moved: &HashSet<String>,
) -> AppResult<()> {
    let originals: HashMap<&str, &Value> = board
        .iter()
        .filter_map(|element| Some((element["id"].as_str()?, element)))
        .collect();
    let updated: HashSet<String> = updates
        .iter()
        .filter_map(|element| element["id"].as_str().map(str::to_owned))
        .collect();
    let mut carried = Vec::new();
    for frame in updates.iter().filter(|element| is_frame(element)) {
        let Some(id) = frame["id"].as_str() else {
            continue;
        };
        let Some(original) = originals.get(id).filter(|_| moved.contains(id)) else {
            continue;
        };
        let dx = number(frame, "x") - number(original, "x");
        let dy = number(frame, "y") - number(original, "y");
        if dx == 0.0 && dy == 0.0 {
            continue;
        }
        for child in board.iter().filter(|element| {
            element["frameId"].as_str() == Some(id)
                && !element["id"]
                    .as_str()
                    .is_some_and(|child_id| updated.contains(child_id))
        }) {
            if is_locked(child) {
                return Err(AppError::Forbidden(format!(
                    "Frame \"{}\" contains locked elements, so an agent cannot move it.",
                    frame["name"].as_str().unwrap_or("frame")
                )));
            }
            let mut child = child.clone();
            child["x"] = json!(number(&child, "x") + dx);
            child["y"] = json!(number(&child, "y") + dy);
            carried.push(child);
        }
    }

    // Attach against the frames as they will be after this update.
    let after: Vec<&Value> = board
        .iter()
        .filter(|element| {
            !element["id"]
                .as_str()
                .is_some_and(|id| updated.contains(id))
        })
        .chain(updates.iter())
        .collect();
    let frames = Frames::of(after);
    for element in updates.iter_mut() {
        let moved_here = element["id"].as_str().is_some_and(|id| moved.contains(id));
        if moved_here && !is_frame(element) {
            if let Value::Object(element) = element {
                frames.attach(element);
            }
        }
    }
    updates.extend(carried);
    Ok(())
}

/// Elements to release when frames are deleted: their unlocked children,
/// with `frameId` cleared. Children being deleted too are skipped.
pub(super) fn release_children(board: &[Value], deleted: &[String]) -> Vec<Value> {
    let deleted: HashSet<&str> = deleted.iter().map(String::as_str).collect();
    let deleted_frames: HashSet<&str> = board
        .iter()
        .filter(|element| is_frame(element))
        .filter_map(|frame| frame["id"].as_str())
        .filter(|id| deleted.contains(id))
        .collect();
    board
        .iter()
        .filter(|element| {
            element["frameId"]
                .as_str()
                .is_some_and(|frame_id| deleted_frames.contains(frame_id))
                && !element["id"]
                    .as_str()
                    .is_some_and(|id| deleted.contains(id))
                && !is_locked(element)
        })
        .map(|element| {
            let mut released = element.clone();
            released["frameId"] = Value::Null;
            released
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: &str, kind: &str, x: f64, y: f64, w: f64, h: f64) -> Value {
        json!({"id": id, "type": kind, "x": x, "y": y, "width": w, "height": h, "rotation": 0, "frameId": null, "locked": false})
    }

    #[test]
    fn frame_names_follow_the_highest_number() {
        assert_eq!(next_frame_name(&[]), "Frame 1");
        let mut a = el("a", "frame", 0.0, 0.0, 10.0, 10.0);
        a["name"] = json!("Frame 4");
        let mut b = el("b", "frame", 0.0, 0.0, 10.0, 10.0);
        b["name"] = json!("Roadmap");
        assert_eq!(next_frame_name(&[a, b]), "Frame 5");
    }

    #[test]
    fn rotated_bounds_grow_around_the_centre() {
        let mut square = el("s", "rectangle", 0.0, 0.0, 100.0, 100.0);
        square["rotation"] = json!(std::f64::consts::FRAC_PI_4);
        let b = bounds(&square);
        assert!((b.width - 141.42).abs() < 0.01);
        assert!((b.center().0 - 50.0).abs() < 1e-9);
    }

    #[test]
    fn new_elements_join_the_innermost_frame_under_their_centre() {
        let board = vec![
            el("outer", "frame", 0.0, 0.0, 1000.0, 1000.0),
            el("inner", "frame", 100.0, 100.0, 200.0, 200.0),
        ];
        let mut drawn = vec![
            el("a", "rectangle", 150.0, 150.0, 50.0, 50.0),
            el("b", "rectangle", 500.0, 500.0, 50.0, 50.0),
            el("c", "rectangle", 5000.0, 0.0, 50.0, 50.0),
            el("f", "frame", 120.0, 120.0, 20.0, 20.0),
        ];
        attach_new(&board, &mut drawn);
        assert_eq!(drawn[0]["frameId"], "inner");
        assert_eq!(drawn[1]["frameId"], "outer");
        assert_eq!(drawn[2]["frameId"], Value::Null);
        assert_eq!(drawn[3]["frameId"], Value::Null);
    }

    #[test]
    fn moving_a_frame_carries_children_and_moved_elements_reattach() {
        let mut child = el("child", "rectangle", 10.0, 10.0, 10.0, 10.0);
        child["frameId"] = json!("f");
        let mut leaving = el("leaving", "rectangle", 20.0, 20.0, 10.0, 10.0);
        leaving["frameId"] = json!("f");
        let board = vec![
            el("f", "frame", 0.0, 0.0, 100.0, 100.0),
            child,
            leaving.clone(),
            el("g", "frame", 500.0, 0.0, 100.0, 100.0),
        ];
        let mut frame = board[0].clone();
        frame["x"] = json!(1000.0);
        let mut moved_leaving = leaving;
        moved_leaving["x"] = json!(520.0);
        let mut updates = vec![frame, moved_leaving];
        let moved: HashSet<String> = ["f".to_owned(), "leaving".to_owned()].into();
        apply_moves(&board, &mut updates, &moved).unwrap();
        assert_eq!(updates.len(), 3);
        assert_eq!(updates[1]["frameId"], "g");
        assert_eq!(updates[2]["id"], "child");
        assert_eq!(updates[2]["x"], 1010.0);
        assert_eq!(updates[2]["frameId"], "f");
    }

    #[test]
    fn frames_with_locked_children_cannot_be_moved() {
        let mut child = el("child", "rectangle", 10.0, 10.0, 10.0, 10.0);
        child["frameId"] = json!("f");
        child["locked"] = json!(true);
        let board = vec![el("f", "frame", 0.0, 0.0, 100.0, 100.0), child];
        let mut frame = board[0].clone();
        frame["y"] = json!(50.0);
        let mut updates = vec![frame];
        let moved: HashSet<String> = ["f".to_owned()].into();
        assert!(apply_moves(&board, &mut updates, &moved).is_err());
        // Recoloring the frame without moving it is fine.
        let mut updates = vec![board[0].clone()];
        assert!(apply_moves(&board, &mut updates, &HashSet::new()).is_ok());
    }

    #[test]
    fn deleting_a_frame_releases_unlocked_children() {
        let mut kept = el("kept", "rectangle", 10.0, 10.0, 10.0, 10.0);
        kept["frameId"] = json!("f");
        let mut locked = kept.clone();
        locked["id"] = json!("locked");
        locked["locked"] = json!(true);
        let mut gone = kept.clone();
        gone["id"] = json!("gone");
        let board = vec![el("f", "frame", 0.0, 0.0, 100.0, 100.0), kept, locked, gone];
        let released = release_children(&board, &["f".to_owned(), "gone".to_owned()]);
        assert_eq!(released.len(), 1);
        assert_eq!(released[0]["id"], "kept");
        assert_eq!(released[0]["frameId"], Value::Null);
        assert!(release_children(&board, &["kept".to_owned()]).is_empty());
    }
}
