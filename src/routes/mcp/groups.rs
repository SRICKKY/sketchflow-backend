//! Grouping. Groups are flat, as in the editor: members share a `groupId`,
//! and selecting one member selects them all. Grouping or ungrouping an
//! element therefore acts on its whole current group, so a group is never
//! split and no element is left in a group of one. Agents never change
//! locked elements, so a group that includes one is refused.

use std::collections::{BTreeSet, HashMap, HashSet};

use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};

use super::{apply_mcp_batch, require_mcp_write_access, McpPrincipal, MAX_DRAW_ELEMENTS};
use crate::{
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct GroupElementsInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    #[schemars(
        description = "IDs of the elements to group (at least 2 once existing groups are included). An element already in a group brings its whole group."
    )]
    element_ids: Vec<String>,
}

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct UngroupElementsInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    #[schemars(description = "Any member of each group to dissolve.")]
    element_ids: Vec<String>,
}

pub(super) async fn group_elements(
    app: &AppState,
    principal: &McpPrincipal,
    input: GroupElementsInput,
) -> AppResult<Value> {
    require_mcp_write_access(app, principal, &input.board_id).await?;
    let snapshot = collaboration::load_snapshot(app, &input.board_id).await?;
    let group_id = group_id(&input.client_operation_id);
    let members = with_whole_groups(&snapshot.elements, &input.element_ids)?;
    if members.len() < 2 {
        return Err(AppError::BadRequest(
            "Grouping needs at least 2 elements.".into(),
        ));
    }
    if already_one_group(&snapshot.elements, &members) {
        return Err(AppError::BadRequest(
            "These elements already form one group.".into(),
        ));
    }
    let upserts = set_group(&snapshot.elements, &members, Some(&group_id));
    let mut result = apply_mcp_batch(
        app,
        principal,
        &input.board_id,
        "group_elements",
        &input.client_operation_id,
        input.base_revision,
        upserts,
        Vec::new(),
    )
    .await?;
    result["groupId"] = json!(group_id);
    result["elementIds"] = json!(members);
    Ok(result)
}

pub(super) async fn ungroup_elements(
    app: &AppState,
    principal: &McpPrincipal,
    input: UngroupElementsInput,
) -> AppResult<Value> {
    require_mcp_write_access(app, principal, &input.board_id).await?;
    let snapshot = collaboration::load_snapshot(app, &input.board_id).await?;
    let grouped: Vec<String> = with_whole_groups(&snapshot.elements, &input.element_ids)?
        .into_iter()
        .filter(|id| {
            snapshot
                .elements
                .iter()
                .any(|element| element["id"] == *id && !element["groupId"].is_null())
        })
        .collect();
    let upserts = set_group(&snapshot.elements, &grouped, None);
    if upserts.is_empty() {
        return Err(AppError::BadRequest(
            "None of these elements is in a group.".into(),
        ));
    }
    let ungrouped: Vec<Value> = upserts
        .iter()
        .map(|element| element["id"].clone())
        .collect();
    let mut result = apply_mcp_batch(
        app,
        principal,
        &input.board_id,
        "ungroup_elements",
        &input.client_operation_id,
        input.base_revision,
        upserts,
        Vec::new(),
    )
    .await?;
    result["elementIds"] = Value::Array(ungrouped);
    Ok(result)
}

/// The requested elements plus every other member of their groups, sorted
/// for a stable result. Unknown, duplicate or locked elements are refused.
fn with_whole_groups(board: &[Value], requested: &[String]) -> AppResult<Vec<String>> {
    if requested.is_empty() || requested.len() > MAX_DRAW_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "Provide between 1 and {MAX_DRAW_ELEMENTS} element IDs."
        )));
    }
    let by_id: HashMap<&str, &Value> = board
        .iter()
        .filter_map(|element| Some((element["id"].as_str()?, element)))
        .collect();
    let mut seen = HashSet::new();
    let mut groups = HashSet::new();
    let mut members = BTreeSet::new();
    for id in requested {
        if !seen.insert(id.as_str()) {
            return Err(AppError::BadRequest("Duplicate element ID.".into()));
        }
        let element = by_id
            .get(id.as_str())
            .ok_or_else(|| AppError::NotFound("Element not found on this board.".into()))?;
        if let Some(group) = element["groupId"]
            .as_str()
            .filter(|group| !group.is_empty())
        {
            groups.insert(group);
        }
        members.insert(id.clone());
    }
    for element in board {
        let in_group = element["groupId"]
            .as_str()
            .is_some_and(|group| groups.contains(group));
        if in_group {
            if let Some(id) = element["id"].as_str() {
                members.insert(id.to_owned());
            }
        }
    }
    if members.len() > MAX_DRAW_ELEMENTS {
        return Err(AppError::BadRequest(format!(
            "A group can hold at most {MAX_DRAW_ELEMENTS} elements."
        )));
    }
    if members.iter().any(|id| {
        by_id
            .get(id.as_str())
            .is_some_and(|element| element["locked"].as_bool() == Some(true))
    }) {
        return Err(AppError::Forbidden(
            "Locked elements cannot be grouped or ungrouped by an agent.".into(),
        ));
    }
    Ok(members.into_iter().collect())
}

/// True when the members are exactly one existing group, so grouping them
/// again would change nothing but the ID.
fn already_one_group(board: &[Value], members: &[String]) -> bool {
    let groups: HashSet<Option<&str>> = members
        .iter()
        .filter_map(|id| board.iter().find(|element| element["id"] == *id))
        .map(|element| {
            element["groupId"]
                .as_str()
                .filter(|group| !group.is_empty())
        })
        .collect();
    groups.len() == 1 && groups.iter().all(Option::is_some)
}

/// Copies of `members` with `groupId` set (or cleared), in `members` order.
fn set_group(board: &[Value], members: &[String], group_id: Option<&str>) -> Vec<Value> {
    members
        .iter()
        .filter_map(|id| board.iter().find(|element| element["id"] == *id))
        .map(|element| {
            let mut element = element.clone();
            element["groupId"] = json!(group_id);
            element
        })
        .collect()
}

/// Stable per operation, so a retried call writes the same group.
fn group_id(client_operation_id: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"group:");
    hasher.update(client_operation_id.as_bytes());
    format!("mcp_group_{}", hex::encode(&hasher.finalize()[..8]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn el(id: &str, group: Option<&str>) -> Value {
        json!({"id": id, "type": "rectangle", "groupId": group, "locked": false})
    }

    fn ids(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn existing_groups_come_along_whole() {
        let board = vec![
            el("a", None),
            el("b", Some("g1")),
            el("c", Some("g1")),
            el("d", None),
        ];
        assert_eq!(
            with_whole_groups(&board, &ids(&["a", "b"])).unwrap(),
            ids(&["a", "b", "c"])
        );
        assert_eq!(
            with_whole_groups(&board, &ids(&["c"])).unwrap(),
            ids(&["b", "c"])
        );
    }

    #[test]
    fn bad_requests_are_refused() {
        let mut locked = el("l", Some("g1"));
        locked["locked"] = json!(true);
        let board = vec![el("a", None), el("b", Some("g1")), locked];
        assert!(with_whole_groups(&board, &[]).is_err());
        assert!(with_whole_groups(&board, &ids(&["a", "a"])).is_err());
        assert!(with_whole_groups(&board, &ids(&["missing"])).is_err());
        // "b" brings locked "l" with it.
        assert!(with_whole_groups(&board, &ids(&["a", "b"])).is_err());
    }

    #[test]
    fn regrouping_one_whole_group_is_detected() {
        let board = vec![el("a", Some("g1")), el("b", Some("g1")), el("c", None)];
        assert!(already_one_group(&board, &ids(&["a", "b"])));
        assert!(!already_one_group(&board, &ids(&["a", "b", "c"])));
        assert!(!already_one_group(&board, &ids(&["c"])));
    }

    #[test]
    fn group_ids_are_stable_per_operation() {
        assert_eq!(group_id("op-1"), group_id("op-1"));
        assert_ne!(group_id("op-1"), group_id("op-2"));
        let board = vec![el("a", None), el("b", Some("old"))];
        let grouped = set_group(&board, &ids(&["a", "b"]), Some("new"));
        assert!(grouped.iter().all(|element| element["groupId"] == "new"));
        let cleared = set_group(&board, &ids(&["b"]), None);
        assert_eq!(cleared[0]["groupId"], Value::Null);
    }
}
