//! Presentation (slideshow) tools. A board's slides live in its
//! `presentation` config. A slide normally follows a canvas frame
//! (`elementId`): the editor shows every frame as a slide, taking its
//! position, size and name from the frame. Slides with no frame are plain
//! rectangles; presenting a slide shows whatever is drawn inside it.

use std::collections::{HashMap, HashSet};

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use super::{require_mcp_write_access, validate_geometry, McpPrincipal};
use crate::{
    authz::BoardRole,
    editor::{schema, store},
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

const MAX_SLIDES: usize = 100;
/// Smallest slide the editor lets people draw.
const MIN_SLIDE_WIDTH: f64 = 120.0;
const MIN_SLIDE_HEIGHT: f64 = 80.0;
const DEFAULT_TRANSITION: &str = "fade";
/// Most build steps a slide gets by default; more rows are merged.
const MAX_DEFAULT_STEPS: usize = 6;
/// Most build steps a slide can have (the editor's limit).
const MAX_STEPS: usize = 200;

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct GetPresentationInput {
    board_id: String,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct SetPresentationInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    #[schemars(
        description = "The complete slide list, in presentation order (at most 100). Keep a slide by passing its id; omit id to add a slide. Slides left out are removed, but every frame on the board still shows as a slide in the editor (after the listed ones), so delete a frame to remove its slide."
    )]
    slides: Vec<SlideInput>,
    #[schemars(description = "Advance slides automatically. Omit to keep the current setting.")]
    auto_play: Option<bool>,
    #[schemars(
        description = "Deck-wide animation settings. Only the fields given change; omit to keep the current settings."
    )]
    flow: Option<FlowInput>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct SlideInput {
    #[schemars(
        description = "ID of an existing slide to keep. Fields left out keep their current values. Omit to create a slide."
    )]
    id: Option<String>,
    #[schemars(
        description = "ID of a frame element on the board. The slide then follows that frame: its position, size and name come from the frame, so x, y, width, height and name can be left out. Preferred over a bare rectangle."
    )]
    frame_id: Option<String>,
    #[schemars(description = "Slide name, 1-80 characters. New slides default to \"Slide N\".")]
    name: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates. Required for a new slide.")]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    x: Option<f64>,
    #[schemars(description = "Top edge in canvas world coordinates. Required for a new slide.")]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    y: Option<f64>,
    #[schemars(
        description = "Width, at least 120. Required for a new slide. 1600x900 suits a 16:9 screen."
    )]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    width: Option<f64>,
    #[schemars(description = "Height, at least 80. Required for a new slide.")]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    height: Option<f64>,
    #[schemars(
        description = "Background color shown while presenting, e.g. #ffffff. Empty string clears it."
    )]
    background: Option<String>,
    #[schemars(description = "Transition into this slide. New slides default to fade.")]
    transition: Option<SlideTransition>,
    #[schemars(
        description = "Seconds to show this slide during auto-play (1-86400). 0 clears it."
    )]
    duration_seconds: Option<u32>,
    #[schemars(description = "Speaker notes, up to 10000 characters. Empty string clears them.")]
    speaker_notes: Option<String>,
    #[schemars(
        description = "Build steps, played in order while presenting: each click reveals the next step's elements. Replaces the slide's steps; [] removes them. Omit to keep them, or, on a new slide, to get default steps (see autoAnimate)."
    )]
    animations: Option<Vec<AnimationInput>>,
    #[schemars(
        description = "Default build steps from what is on the slide: the top row (usually the title) shows at once, then each lower row slides up on its own click. Grouped elements and a box's label move together, and an arrow appears with the later element it connects. New slides get these unless animations is given or this is false; true rebuilds them for an existing slide. Draw the slide's content before calling this."
    )]
    auto_animate: Option<bool>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct AnimationInput {
    #[schemars(
        description = "Elements that appear together in this step (1-500). A box's bound label follows the box; frames can't be animated."
    )]
    element_ids: Vec<String>,
    #[schemars(description = "How they appear. Default slide-up.")]
    effect: Option<AnimationEffect>,
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum AnimationEffect {
    FadeIn,
    SlideUp,
    SlideDown,
    SlideLeft,
    SlideRight,
}

impl AnimationEffect {
    fn as_str(self) -> &'static str {
        match self {
            Self::FadeIn => "fade-in",
            Self::SlideUp => "slide-up",
            Self::SlideDown => "slide-down",
            Self::SlideLeft => "slide-left",
            Self::SlideRight => "slide-right",
        }
    }
}

#[derive(Debug, Clone, Copy, Deserialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum SlideTransition {
    None,
    Fade,
    Slide,
}

impl SlideTransition {
    fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Fade => "fade",
            Self::Slide => "slide",
        }
    }
}

#[derive(Debug, Default, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct FlowInput {
    #[serde(skip_serializing_if = "Option::is_none")]
    animation: Option<FlowAnimation>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Use custom together with easingCurve.")]
    easing: Option<FlowEasing>,
    #[serde(skip_serializing_if = "Option::is_none")]
    easing_curve: Option<EasingCurve>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Seconds, 0.05-5.")]
    transition_duration_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Seconds before a transition starts, 0-3.")]
    delay_seconds: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    framing_strategy: Option<FramingStrategy>,
    #[serde(skip_serializing_if = "Option::is_none")]
    parallax_depth: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    motion_blur: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    motion_blur_intensity: Option<MotionBlurIntensity>,
    #[serde(skip_serializing_if = "Option::is_none")]
    navigation_mode: Option<NavigationMode>,
    #[serde(skip_serializing_if = "Option::is_none")]
    #[schemars(description = "Seconds between slides in timed-auto mode, 1-300.")]
    navigation_interval_seconds: Option<f64>,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum FlowAnimation {
    SmoothPanZoom,
    SmartAnimate,
    LinearSlide,
    Dissolve,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum FlowEasing {
    EaseInOut,
    EaseIn,
    EaseOut,
    Linear,
    Custom,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(deny_unknown_fields)]
struct EasingCurve {
    x1: f64,
    y1: f64,
    x2: f64,
    y2: f64,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum FramingStrategy {
    DynamicZoom,
    FitBounds,
    CenterFrame,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "lowercase")]
enum MotionBlurIntensity {
    Low,
    Medium,
    High,
}

#[derive(Debug, Deserialize, Serialize, JsonSchema)]
#[serde(rename_all = "kebab-case")]
enum NavigationMode {
    ClickKeys,
    TimedAuto,
}

/// The stored config with slides in presentation order, plus the revision.
async fn load_presentation(app: &AppState, board_id: &str) -> AppResult<(Value, i64)> {
    let (presentation, revision) = sqlx::query_as::<_, (Option<Value>, i64)>(
        "SELECT b.presentation, COALESCE(s.revision, 0)
         FROM boards b
         LEFT JOIN board_collaboration_state s ON s.board_id = b.id
         WHERE b.id = $1 AND b.deleted_at IS NULL",
    )
    .bind(board_id)
    .fetch_optional(&app.db)
    .await?
    .ok_or_else(|| AppError::NotFound("Board not found.".into()))?;
    let mut presentation = match presentation {
        Some(Value::Object(object)) => object,
        _ => Map::new(),
    };
    let mut slides = presentation
        .remove("frames")
        .and_then(|frames| match frames {
            Value::Array(frames) => Some(frames),
            _ => None,
        })
        .unwrap_or_default();
    slides.sort_by(|a, b| {
        let order = |slide: &Value| slide["order"].as_f64().unwrap_or(f64::MAX);
        order(a)
            .total_cmp(&order(b))
            .then_with(|| a["id"].as_str().cmp(&b["id"].as_str()))
    });
    presentation.insert("frames".into(), Value::Array(slides));
    Ok((Value::Object(presentation), revision))
}

fn presentation_result(board_id: &str, revision: i64, presentation: &Value) -> Value {
    json!({
        "boardId": board_id,
        "revision": revision,
        "slides": presentation["frames"],
        "autoPlay": presentation.get("autoPlay").cloned().unwrap_or(Value::Bool(false)),
        "flow": presentation.get("flow").cloned().unwrap_or_else(|| json!({})),
    })
}

pub(super) async fn get_presentation(
    app: &AppState,
    principal: &McpPrincipal,
    input: GetPresentationInput,
) -> AppResult<Value> {
    crate::routes::mcp::require_ai_board_role(
        &app.db,
        &input.board_id,
        &principal.user_id,
        BoardRole::Viewer,
    )
    .await?;
    let (presentation, revision) = load_presentation(app, &input.board_id).await?;
    Ok(presentation_result(
        &input.board_id,
        revision,
        &presentation,
    ))
}

pub(super) async fn set_presentation(
    app: &AppState,
    principal: &McpPrincipal,
    input: SetPresentationInput,
) -> AppResult<Value> {
    require_mcp_write_access(app, principal, &input.board_id).await?;
    store::validate_client_operation_id(&input.client_operation_id)?;
    let (current, _) = load_presentation(app, &input.board_id).await?;
    let elements = load_elements(app, &input.board_id).await?;
    let next = build_presentation(&current, &input, &elements)?;
    let next = schema::presentation(&next)?;
    let operation = store::save_presentation(
        &app.db,
        &input.board_id,
        &principal.user_id,
        &input.client_operation_id,
        input.base_revision,
        next.clone(),
    )
    .await?;
    // Presentation changes carry no element batch, so editors re-sync.
    collaboration::broadcast_editor_operation(
        &app.collaboration,
        &input.board_id,
        &operation,
        true,
    )
    .await;
    if !operation.replayed {
        store::maybe_create_auto_version(&app.db, &input.board_id, &principal.user_id).await;
    }
    tracing::info!(
        subsystem = "mcp",
        event = "presentation_saved",
        user_id = %principal.user_id,
        client_id = %principal.client_id,
        grant_id = %principal.grant_id,
        board_id = %input.board_id,
        operation_id = %operation.client_operation_id,
        revision = operation.revision,
        replayed = operation.replayed,
        slides = input.slides.len(),
        "MCP presentation saved"
    );
    let mut result = presentation_result(&input.board_id, operation.revision, &next);
    result["operationId"] = json!(operation.client_operation_id);
    result["replayed"] = json!(operation.replayed);
    Ok(result)
}

/// A frame element's rectangle and name.
#[derive(Debug, Clone)]
struct FrameRect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
    name: String,
}

/// Every element on the board.
async fn load_elements(app: &AppState, board_id: &str) -> AppResult<Vec<Value>> {
    Ok(
        sqlx::query_scalar("SELECT data FROM board_elements WHERE board_id = $1")
            .bind(board_id)
            .fetch_all(&app.db)
            .await?,
    )
}

/// The board's frame elements by id.
fn frames_of(elements: &[Value]) -> HashMap<String, FrameRect> {
    elements
        .iter()
        .filter(|data| data["type"] == "frame")
        .filter_map(|data| {
            let number = |key: &str| data[key].as_f64();
            Some((
                data["id"].as_str()?.to_owned(),
                FrameRect {
                    x: number("x")?,
                    y: number("y")?,
                    width: number("width")?,
                    height: number("height")?,
                    name: data["name"].as_str().unwrap_or_default().to_owned(),
                },
            ))
        })
        .collect()
}

/// Applies the requested slide list and settings to the current config.
/// Applying the same input to its own result changes nothing, so a retried
/// call saves exactly what the first call saved and is replayed, not refused.
fn build_presentation(
    current: &Value,
    input: &SetPresentationInput,
    elements: &[Value],
) -> AppResult<Value> {
    let frames = &frames_of(elements);
    if input.slides.len() > MAX_SLIDES {
        return Err(AppError::BadRequest(format!(
            "A presentation supports at most {MAX_SLIDES} slides."
        )));
    }
    let existing: Vec<&Map<String, Value>> = current["frames"]
        .as_array()
        .map(|frames| frames.iter().filter_map(Value::as_object).collect())
        .unwrap_or_default();
    let mut seen_ids = HashSet::new();
    let mut slides = Vec::with_capacity(input.slides.len());
    for (index, slide) in input.slides.iter().enumerate() {
        let mut out = match &slide.id {
            Some(id) => existing
                .iter()
                .find(|current| current.get("id").and_then(Value::as_str) == Some(id))
                .map(|current| (*current).clone())
                .ok_or_else(|| {
                    AppError::NotFound(format!(
                        "Slide {id} is not on this board. Omit id to add a new slide."
                    ))
                })?,
            None => {
                let mut out = Map::new();
                out.insert(
                    "id".into(),
                    json!(slide_id(&input.client_operation_id, index)),
                );
                out.insert("transition".into(), json!(DEFAULT_TRANSITION));
                out
            }
        };
        let id = out["id"].as_str().unwrap_or_default().to_owned();
        if !seen_ids.insert(id.clone()) {
            return Err(AppError::BadRequest(format!("Slide {id} is listed twice.")));
        }
        let is_new = slide.id.is_none();
        let frame = match &slide.frame_id {
            Some(frame_id) => {
                let frame = frames.get(frame_id).ok_or_else(|| {
                    AppError::NotFound(format!(
                        "Frame {frame_id} is not on this board (slide {}).",
                        index + 1
                    ))
                })?;
                out.insert("elementId".into(), json!(frame_id));
                Some(frame)
            }
            None => None,
        };
        let frame_name = frame
            .map(|frame| frame.name.trim())
            .filter(|name| !name.is_empty());
        for (key, value) in [
            ("x", slide.x.or(frame.map(|frame| frame.x))),
            ("y", slide.y.or(frame.map(|frame| frame.y))),
            ("width", slide.width.or(frame.map(|frame| frame.width))),
            ("height", slide.height.or(frame.map(|frame| frame.height))),
        ] {
            match value {
                Some(value) => {
                    out.insert(key.into(), json!(value));
                }
                None if is_new => {
                    return Err(AppError::BadRequest(format!(
                        "New slides need a frameId, or x, y, width and height (slide {}).",
                        index + 1
                    )));
                }
                None => {}
            }
        }
        let number = |key: &str| out.get(key).and_then(Value::as_f64).unwrap_or(0.0);
        let (x, y, width, height) = (number("x"), number("y"), number("width"), number("height"));
        validate_geometry(x, y, width, height)?;
        if width < MIN_SLIDE_WIDTH || height < MIN_SLIDE_HEIGHT {
            return Err(AppError::BadRequest(format!(
                "Slides must be at least {MIN_SLIDE_WIDTH}x{MIN_SLIDE_HEIGHT} (slide {}).",
                index + 1
            )));
        }
        match slide.name.as_deref().or(frame_name) {
            Some(name) => {
                out.insert("name".into(), json!(name));
            }
            None if is_new => {
                // Named by position, not by the names already on the board,
                // so a retry against the saved result yields the same name.
                out.insert("name".into(), json!(format!("Slide {}", index + 1)));
            }
            None => {}
        }
        set_or_clear(&mut out, "background", slide.background.as_deref());
        set_or_clear(&mut out, "speakerNotes", slide.speaker_notes.as_deref());
        if let Some(transition) = slide.transition {
            out.insert("transition".into(), json!(transition.as_str()));
        }
        match slide.duration_seconds {
            Some(0) => {
                out.remove("durationSeconds");
            }
            Some(seconds) => {
                out.insert("durationSeconds".into(), json!(seconds));
            }
            None => {}
        }
        let rect = Rect {
            x,
            y,
            width,
            height,
        };
        let slide_frame = out.get("elementId").and_then(Value::as_str);
        let steps = match (&slide.animations, slide.auto_animate) {
            (Some(steps), _) => Some(explicit_steps(steps, elements, &id, index)?),
            (None, Some(true)) => Some(default_steps(elements, rect, slide_frame, &id)),
            (None, Some(false)) if is_new => Some(Vec::new()),
            (None, None) if is_new => Some(default_steps(elements, rect, slide_frame, &id)),
            _ => None,
        };
        match steps {
            Some(steps) if steps.is_empty() => {
                out.remove("animations");
            }
            Some(steps) => {
                out.insert("animations".into(), Value::Array(steps));
            }
            None => {}
        }
        out.insert("order".into(), json!(index));
        slides.push(Value::Object(out));
    }

    let mut presentation = current.as_object().cloned().unwrap_or_default();
    presentation.insert("frames".into(), Value::Array(slides));
    if let Some(auto_play) = input.auto_play {
        presentation.insert("autoPlay".into(), json!(auto_play));
    }
    if let Some(flow) = &input.flow {
        let mut merged = presentation
            .get("flow")
            .and_then(Value::as_object)
            .cloned()
            .unwrap_or_default();
        if let Value::Object(changes) =
            serde_json::to_value(flow).map_err(|error| AppError::Internal(error.into()))?
        {
            merged.extend(changes);
        }
        presentation.insert("flow".into(), Value::Object(merged));
    }
    Ok(Value::Object(presentation))
}

fn set_or_clear(slide: &mut Map<String, Value>, key: &str, value: Option<&str>) {
    match value {
        Some("") => {
            slide.remove(key);
        }
        Some(value) => {
            slide.insert(key.into(), json!(value));
        }
        None => {}
    }
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: f64,
    y: f64,
    width: f64,
    height: f64,
}

impl Rect {
    fn union(self, other: Rect) -> Rect {
        let x = self.x.min(other.x);
        let y = self.y.min(other.y);
        Rect {
            x,
            y,
            width: (self.x + self.width).max(other.x + other.width) - x,
            height: (self.y + self.height).max(other.y + other.height) - y,
        }
    }

    fn center(self) -> (f64, f64) {
        (self.x + self.width / 2.0, self.y + self.height / 2.0)
    }

    fn contains_point(self, (x, y): (f64, f64)) -> bool {
        x >= self.x && y >= self.y && x <= self.x + self.width && y <= self.y + self.height
    }
}

fn element_rect(element: &Value) -> Rect {
    let bounds = super::render::element_bounds(element);
    Rect {
        x: bounds.x,
        y: bounds.y,
        width: bounds.width,
        height: bounds.height,
    }
}

fn text<'a>(element: &'a Value, key: &str) -> Option<&'a str> {
    element[key].as_str().filter(|value| !value.is_empty())
}

/// A text element drawn inside a shape; it plays with its shape.
fn is_bound_label(element: &Value) -> bool {
    element["type"] == "text" && text(element, "containerId").is_some()
}

/// Ids stay within the editor's 100 characters however long the slide id.
fn step_id(slide_id: &str, index: usize) -> String {
    let prefix: String = slide_id.chars().take(80).collect();
    format!("{prefix}-step-{}", index + 1)
}

/// The steps an agent asked for, checked against the board.
fn explicit_steps(
    steps: &[AnimationInput],
    elements: &[Value],
    slide_id: &str,
    slide_index: usize,
) -> AppResult<Vec<Value>> {
    if steps.len() > MAX_STEPS {
        return Err(AppError::BadRequest(format!(
            "A slide supports at most {MAX_STEPS} build steps (slide {}).",
            slide_index + 1
        )));
    }
    let by_id: HashMap<&str, &Value> = elements
        .iter()
        .filter_map(|element| Some((element["id"].as_str()?, element)))
        .collect();
    steps
        .iter()
        .enumerate()
        .map(|(index, step)| {
            if step.element_ids.is_empty() {
                return Err(AppError::BadRequest(format!(
                    "Build step {} on slide {} has no elements.",
                    index + 1,
                    slide_index + 1
                )));
            }
            for element_id in &step.element_ids {
                match by_id.get(element_id.as_str()) {
                    None => {
                        return Err(AppError::NotFound(format!(
                            "Element {element_id} is not on this board (slide {}, step {}).",
                            slide_index + 1,
                            index + 1
                        )))
                    }
                    Some(element) if element["type"] == "frame" => {
                        return Err(AppError::BadRequest(format!(
                            "Frames can't be animated; animate the elements inside {element_id} instead."
                        )))
                    }
                    Some(_) => {}
                }
            }
            Ok(json!({
                "id": step_id(slide_id, index),
                "elementIds": step.element_ids,
                "effect": step.effect.unwrap_or(AnimationEffect::SlideUp).as_str(),
            }))
        })
        .collect()
}

/// Default build steps for a slide: its content in reading order, the top
/// row shown at once and each lower row on its own click. Groups and a
/// box's label stay together; a connector joins the later of the elements
/// it links. Deterministic, so a retried call saves the same steps.
fn default_steps(
    elements: &[Value],
    slide: Rect,
    slide_frame: Option<&str>,
    slide_id: &str,
) -> Vec<Value> {
    let inside: Vec<&Value> = elements
        .iter()
        .filter(|element| {
            element["type"] != "frame"
                && !is_bound_label(element)
                && text(element, "id").is_some()
                && text(element, "id") != slide_frame
                && slide.contains_point(element_rect(element).center())
        })
        .collect();
    let connector_ends = |element: &Value| -> Vec<String> {
        ["startBinding", "endBinding"]
            .iter()
            .filter_map(|key| text(&element[*key], "elementId").map(str::to_owned))
            .collect()
    };
    // Units: a group, or an element on its own. Bound connectors wait.
    let mut units: Vec<(Rect, Vec<String>)> = Vec::new();
    let mut unit_of_group: HashMap<String, usize> = HashMap::new();
    let mut unit_of_element: HashMap<String, usize> = HashMap::new();
    let mut connectors = Vec::new();
    for element in &inside {
        let id = text(element, "id").unwrap_or_default().to_owned();
        if matches!(text(element, "type"), Some("arrow" | "line"))
            && !connector_ends(element).is_empty()
        {
            connectors.push(*element);
            continue;
        }
        let rect = element_rect(element);
        let unit = match text(element, "groupId") {
            Some(group) => match unit_of_group.get(group) {
                Some(&unit) => {
                    units[unit].0 = units[unit].0.union(rect);
                    units[unit].1.push(id.clone());
                    unit
                }
                None => {
                    units.push((rect, vec![id.clone()]));
                    unit_of_group.insert(group.to_owned(), units.len() - 1);
                    units.len() - 1
                }
            },
            None => {
                units.push((rect, vec![id.clone()]));
                units.len() - 1
            }
        };
        unit_of_element.insert(id, unit);
    }
    // Rows, top to bottom: a unit whose centre falls within the current
    // row's height joins it.
    let mut order: Vec<usize> = (0..units.len()).collect();
    order.sort_by(|&a, &b| {
        let (ra, rb) = (units[a].0, units[b].0);
        ra.y.total_cmp(&rb.y)
            .then(ra.x.total_cmp(&rb.x))
            .then_with(|| units[a].1.cmp(&units[b].1))
    });
    let mut rows: Vec<(Rect, Vec<usize>)> = Vec::new();
    for unit in order {
        let rect = units[unit].0;
        match rows.last_mut() {
            Some((row, members))
                if rect.center().1 >= row.y && rect.center().1 <= row.y + row.height =>
            {
                *row = row.union(rect);
                members.push(unit);
            }
            _ => rows.push((rect, vec![unit])),
        }
    }
    if rows.len() < 2 {
        return Vec::new();
    }
    // Row 0 stays visible; the rest become at most MAX_DEFAULT_STEPS steps.
    let later = rows.len() - 1;
    let step_count = later.min(MAX_DEFAULT_STEPS);
    let mut step_of_unit: HashMap<usize, Option<usize>> = HashMap::new();
    for (row_index, (_, members)) in rows.iter().enumerate() {
        let step = (row_index > 0).then(|| (row_index - 1) * step_count / later);
        for unit in members {
            step_of_unit.insert(*unit, step);
        }
    }
    let mut steps: Vec<Vec<String>> = vec![Vec::new(); step_count];
    for (unit, (_, ids)) in units.iter().enumerate() {
        if let Some(Some(step)) = step_of_unit.get(&unit) {
            steps[*step].extend(ids.iter().cloned());
        }
    }
    for connector in connectors {
        // Plays with the later end; an end that is shown from the start, or
        // off the slide, adds nothing.
        let step = connector_ends(connector)
            .iter()
            .filter_map(|end| unit_of_element.get(end))
            .filter_map(|unit| step_of_unit.get(unit).copied().flatten())
            .max();
        if let (Some(step), Some(id)) = (step, text(connector, "id")) {
            steps[step].push(id.to_owned());
        }
    }
    steps
        .into_iter()
        .filter(|ids| !ids.is_empty())
        .enumerate()
        .map(|(index, ids)| {
            json!({
                "id": step_id(slide_id, index),
                "elementIds": ids,
                "effect": "slide-up",
            })
        })
        .collect()
}

/// Stable per operation, so a retried call saves the same slides.
fn slide_id(client_operation_id: &str, index: usize) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"slide:");
    hasher.update(client_operation_id.as_bytes());
    hasher.update((index as u64).to_be_bytes());
    format!("mcp_slide_{}", hex::encode(&hasher.finalize()[..12]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(value: Value) -> SetPresentationInput {
        let mut value = value;
        value["boardId"] = json!("board-1");
        value["baseRevision"] = json!(3);
        value["clientOperationId"] = json!("op-1");
        serde_json::from_value(value).unwrap()
    }

    fn current() -> Value {
        json!({
            "frames": [
                {"id": "a", "name": "Intro", "order": 0, "x": 0, "y": 0, "width": 1600, "height": 900, "transition": "none", "speakerNotes": "hello"},
                {"id": "b", "name": "Slide 2", "order": 1, "x": 1700, "y": 0, "width": 1600, "height": 900}
            ],
            "autoPlay": true,
            "flow": {"animation": "dissolve", "delaySeconds": 1}
        })
    }

    #[test]
    fn slides_can_follow_a_frame() {
        let frames = vec![json!({
            "id": "frame-1", "type": "frame", "name": "Agenda",
            "x": 40.0, "y": 50.0, "width": 1600.0, "height": 900.0
        })];
        let request = input(
            json!({"slides": [{"frameId": "frame-1"}, {"id": "a", "frameId": "frame-1", "name": "Kept"}]}),
        );
        let built = build_presentation(&current(), &request, &frames).unwrap();
        let slides = built["frames"].as_array().unwrap();
        assert_eq!(slides[0]["elementId"], "frame-1");
        assert_eq!(slides[0]["name"], "Agenda");
        assert_eq!(slides[0]["x"], 40.0);
        assert_eq!(slides[0]["height"], 900.0);
        assert_eq!(slides[1]["name"], "Kept");
        assert_eq!(slides[1]["x"], 40.0);
        schema::presentation(&built).unwrap();
        let missing = input(json!({"slides": [{"frameId": "nope"}]}));
        assert!(build_presentation(&current(), &missing, &frames).is_err());
    }

    #[test]
    fn new_slides_get_stable_ids_default_names_and_fade() {
        let request = input(json!({"slides": [
            {"id": "a"},
            {"x": 3400, "y": 0, "width": 1600, "height": 900},
            {"x": 5100, "y": 0, "width": 1600, "height": 900, "name": "Outro"}
        ]}));
        let built = build_presentation(&current(), &request, &[]).unwrap();
        let again = build_presentation(&current(), &request, &[]).unwrap();
        assert_eq!(built, again);
        // A retry sees the saved result as the current state.
        assert_eq!(build_presentation(&built, &request, &[]).unwrap(), built);
        let slides = built["frames"].as_array().unwrap();
        assert_eq!(slides.len(), 2 + 1);
        assert_eq!(slides[0]["name"], "Intro");
        assert_eq!(slides[0]["speakerNotes"], "hello");
        assert_eq!(slides[1]["name"], "Slide 2");
        assert_eq!(slides[1]["transition"], "fade");
        assert!(slides[1]["id"].as_str().unwrap().starts_with("mcp_slide_"));
        assert_eq!(slides[2]["name"], "Outro");
        assert_eq!(
            slides
                .iter()
                .map(|s| s["order"].clone())
                .collect::<Vec<_>>(),
            vec![json!(0), json!(1), json!(2)]
        );
        // Untouched settings are kept.
        assert_eq!(built["autoPlay"], true);
        assert_eq!(built["flow"]["animation"], "dissolve");
        schema::presentation(&built).unwrap();
    }

    #[test]
    fn existing_slides_can_be_reordered_edited_and_cleared() {
        let request = input(json!({
            "slides": [
                {"id": "b", "x": 10, "speakerNotes": "notes", "durationSeconds": 30},
                {"id": "a", "speakerNotes": "", "transition": "slide"}
            ],
            "autoPlay": false,
            "flow": {"easing": "linear"}
        }));
        let built = build_presentation(&current(), &request, &[]).unwrap();
        let slides = built["frames"].as_array().unwrap();
        assert_eq!(slides[0]["id"], "b");
        assert_eq!(slides[0]["x"], 10.0);
        assert_eq!(slides[0]["width"], 1600);
        assert_eq!(slides[0]["durationSeconds"], 30);
        assert_eq!(slides[1]["id"], "a");
        assert!(slides[1].get("speakerNotes").is_none());
        assert_eq!(slides[1]["transition"], "slide");
        assert_eq!(built["autoPlay"], false);
        assert_eq!(build_presentation(&built, &request, &[]).unwrap(), built);
        assert_eq!(
            built["flow"],
            json!({"animation": "dissolve", "delaySeconds": 1, "easing": "linear"})
        );
        schema::presentation(&built).unwrap();
    }

    #[test]
    fn invalid_slide_lists_are_rejected() {
        let cases = [
            json!({"slides": [{"id": "missing"}]}),
            json!({"slides": [{"id": "a"}, {"id": "a"}]}),
            json!({"slides": [{"x": 0, "y": 0, "width": 1600}]}),
            json!({"slides": [{"x": 0, "y": 0, "width": 100, "height": 900}]}),
            json!({"slides": [{"x": 2_000_000, "y": 0, "width": 1600, "height": 900}]}),
        ];
        for case in cases {
            assert!(
                build_presentation(&current(), &input(case.clone()), &[]).is_err(),
                "{case}"
            );
        }
        let empty = build_presentation(&current(), &input(json!({"slides": []})), &[]).unwrap();
        assert_eq!(empty["frames"], json!([]));
    }

    fn el(id: &str, kind: &str, x: f64, y: f64, width: f64, height: f64) -> Value {
        json!({"id": id, "type": kind, "x": x, "y": y, "width": width, "height": height})
    }

    /// A 1600x900 frame slide: a title, two grouped cards with a label, a
    /// card on the third row joined by an arrow, and something off-slide.
    fn deck() -> Vec<Value> {
        let mut label = el("label", "text", 120.0, 330.0, 200.0, 40.0);
        label["containerId"] = json!("card-a");
        let mut card_a = el("card-a", "rectangle", 100.0, 300.0, 400.0, 200.0);
        card_a["groupId"] = json!("g1");
        let mut card_b = el("card-b", "rectangle", 600.0, 300.0, 400.0, 200.0);
        card_b["groupId"] = json!("g1");
        let mut arrow = el("arrow", "arrow", 300.0, 500.0, 0.0, 100.0);
        arrow["points"] = json!([{"x": 0, "y": 0}, {"x": 0, "y": 100}]);
        arrow["startBinding"] = json!({"elementId": "card-a"});
        arrow["endBinding"] = json!({"elementId": "card-c"});
        vec![
            el("frame-1", "frame", 0.0, 0.0, 1600.0, 900.0),
            el("title", "text", 100.0, 60.0, 900.0, 80.0),
            el("subtitle", "text", 1100.0, 70.0, 300.0, 60.0),
            card_a,
            card_b,
            label,
            el("card-c", "ellipse", 100.0, 620.0, 400.0, 200.0),
            arrow,
            el("elsewhere", "rectangle", 5000.0, 0.0, 100.0, 100.0),
        ]
    }

    fn steps(slide: &Value) -> Vec<(Vec<String>, String)> {
        slide["animations"]
            .as_array()
            .map(|steps| {
                steps
                    .iter()
                    .map(|step| {
                        let ids = step["elementIds"]
                            .as_array()
                            .unwrap()
                            .iter()
                            .map(|id| id.as_str().unwrap().to_owned())
                            .collect();
                        (ids, step["effect"].as_str().unwrap().to_owned())
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    #[test]
    fn new_slides_build_row_by_row_by_default() {
        let request = input(json!({"slides": [{"frameId": "frame-1"}]}));
        let built = build_presentation(&json!({}), &request, &deck()).unwrap();
        let slide = &built["frames"][0];
        // The title row shows at once; the grouped cards, then the last card
        // with the arrow that reaches it. Labels, frames and off-slide
        // elements are left out.
        assert_eq!(
            steps(slide),
            vec![
                (vec!["card-a".into(), "card-b".into()], "slide-up".into()),
                (vec!["card-c".into(), "arrow".into()], "slide-up".into()),
            ]
        );
        let id = slide["id"].as_str().unwrap();
        assert_eq!(slide["animations"][0]["id"], format!("{id}-step-1"));
        schema::presentation(&built).unwrap();
        // A retry saves the same steps.
        assert_eq!(
            build_presentation(&built, &request, &deck()).unwrap(),
            built
        );
    }

    #[test]
    fn many_rows_are_merged_into_a_few_steps() {
        let mut elements = vec![el("frame-1", "frame", 0.0, 0.0, 1600.0, 2000.0)];
        for row in 0..12 {
            elements.push(el(
                &format!("r{row}"),
                "rectangle",
                100.0,
                20.0 + row as f64 * 150.0,
                300.0,
                100.0,
            ));
        }
        let request = input(json!({"slides": [{"frameId": "frame-1"}]}));
        let built = build_presentation(&json!({}), &request, &elements).unwrap();
        let built_steps = steps(&built["frames"][0]);
        assert_eq!(built_steps.len(), MAX_DEFAULT_STEPS);
        let animated: Vec<String> = built_steps.into_iter().flat_map(|(ids, _)| ids).collect();
        assert_eq!(animated.len(), 11);
        assert!(!animated.contains(&"r0".to_owned()));
    }

    #[test]
    fn animations_can_be_chosen_turned_off_or_rebuilt() {
        let chosen = input(json!({"slides": [{"frameId": "frame-1", "animations": [
            {"elementIds": ["title"], "effect": "fade-in"},
            {"elementIds": ["card-c", "card-a"]}
        ]}]}));
        let built = build_presentation(&json!({}), &chosen, &deck()).unwrap();
        assert_eq!(
            steps(&built["frames"][0]),
            vec![
                (vec!["title".into()], "fade-in".into()),
                (vec!["card-c".into(), "card-a".into()], "slide-up".into()),
            ]
        );
        schema::presentation(&built).unwrap();

        let off = input(json!({"slides": [{"frameId": "frame-1", "autoAnimate": false}]}));
        let plain = build_presentation(&json!({}), &off, &deck()).unwrap();
        assert!(plain["frames"][0].get("animations").is_none());

        // Existing slides keep their steps unless asked.
        let id = plain["frames"][0]["id"].as_str().unwrap().to_owned();
        let keep = input(json!({"slides": [{"id": id, "speakerNotes": "hi"}]}));
        let kept = build_presentation(&plain, &keep, &deck()).unwrap();
        assert!(kept["frames"][0].get("animations").is_none());
        let rebuild = input(json!({"slides": [{"id": id, "autoAnimate": true}]}));
        let rebuilt = build_presentation(&plain, &rebuild, &deck()).unwrap();
        assert_eq!(steps(&rebuilt["frames"][0]).len(), 2);
        let clear = input(json!({"slides": [{"id": id, "animations": []}]}));
        let cleared = build_presentation(&rebuilt, &clear, &deck()).unwrap();
        assert!(cleared["frames"][0].get("animations").is_none());
    }

    #[test]
    fn animations_must_name_elements_on_the_board() {
        for case in [
            json!([{"elementIds": ["missing"]}]),
            json!([{"elementIds": []}]),
            json!([{"elementIds": ["frame-1"]}]),
            json!([{"elementIds": ["title"], "effect": "spin"}]),
        ] {
            let result = serde_json::from_value::<SetPresentationInput>(json!({
                "boardId": "b", "baseRevision": 0, "clientOperationId": "op",
                "slides": [{"frameId": "frame-1", "animations": case.clone()}]
            }))
            .map_err(|error| error.to_string())
            .and_then(|request| {
                build_presentation(&json!({}), &request, &deck()).map_err(|error| error.to_string())
            });
            assert!(result.is_err(), "{case}");
        }
    }

    #[test]
    fn unknown_fields_are_refused() {
        let mut value =
            json!({"slides": [{"x": 0, "y": 0, "width": 1600, "height": 900, "order": 4}]});
        value["boardId"] = json!("board-1");
        value["baseRevision"] = json!(0);
        value["clientOperationId"] = json!("op");
        assert!(serde_json::from_value::<SetPresentationInput>(value).is_err());
    }

    #[test]
    fn flow_values_use_the_editor_spelling() {
        let flow: FlowInput = serde_json::from_value(json!({
            "animation": "smooth-pan-zoom",
            "navigationMode": "timed-auto",
            "navigationIntervalSeconds": 5
        }))
        .unwrap();
        assert_eq!(
            serde_json::to_value(flow).unwrap(),
            json!({"animation": "smooth-pan-zoom", "navigationMode": "timed-auto", "navigationIntervalSeconds": 5.0})
        );
    }
}
