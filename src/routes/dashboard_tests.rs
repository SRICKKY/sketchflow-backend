use super::*;
use axum::{
    body::{to_bytes, Body},
    http::Request,
};
use sqlx::postgres::{PgConnectOptions, PgPoolOptions};
use std::{str::FromStr, sync::Arc};
use tower::ServiceExt;
use tower_cookies::CookieManagerLayer;

/// A real diagram (the UI's flowchart template): shapes, bound labels and
/// bound arrows, as the UI sends when creating a board from a built-in.
fn starter_elements() -> Vec<Value> {
    serde_json::from_str(include_str!("testdata/flowchart-elements.json")).unwrap()
}

#[test]
fn validates_names_roles_and_template_input() {
    assert!(name(" ", 80).is_err());
    assert_eq!(name(" Board ", 80).unwrap(), "Board");
    assert!(name(&"a".repeat(81), 80).is_err());
    assert!(crate::workspaces::onboarding::workspace_name("a").is_err());
    assert!(crate::workspaces::onboarding::workspace_name(&"a".repeat(41)).is_err());
    assert!(member_role("OWNER", true).is_err());
    assert!(member_role("OWNER", false).is_err());
    assert!(member_role("admin", true).is_err());
    assert!(member_role("EDITOR", true).is_err());
    assert!(member_role("MEMBER", false).is_err());
    assert!(member_role("ADMIN", true).is_ok());
    assert!(member_role("VIEWER", false).is_ok());
    assert!(template_description(Some("x".repeat(201))).is_err());
    assert!(serde_json::from_value::<ImportTemplateInput>(json!({
        "name":"test","elements":[],"appState":{}
    }))
    .is_err());
    assert!(validate_template_elements(&[json!({"id":"x","type":"script"})]).is_err());
    assert!(validate_template_elements(&[
        json!({"id":"x","type":"text"}),
        json!({"id":"x","type":"text"})
    ])
    .is_err());
}

#[test]
fn board_input_accepts_client_elements() {
    let input: BoardInput = serde_json::from_value(json!({
        "name": "Flowchart",
        "elements": starter_elements(),
    }))
    .unwrap();
    assert_eq!(input.elements.unwrap().len(), starter_elements().len());
    assert!(serde_json::from_value::<BoardInput>(json!({"element": []})).is_err());
}

#[test]
fn validates_opaque_board_cursor() {
    let timestamp = "2026-10-24T09:00:00.123456Z";
    let encode = |value: Value| URL_SAFE_NO_PAD.encode(value.to_string());
    let cursor = encode(json!({"updatedAt":timestamp,"id":"board-123"}));
    let decoded = BoardCursor::decode(&cursor).unwrap();
    assert_eq!(decoded.id, "board-123");
    assert_eq!(decoded.sort_by, "updated");
    let name_cursor = encode(json!({"sortBy":"name","name":"Board X","id":"board-123"}));
    assert_eq!(
        BoardCursor::decode(&name_cursor).unwrap().name.as_deref(),
        Some("Board X")
    );
    for value in [
        "",
        "not-a-cursor",
        &"x".repeat(1025),
        &encode(json!({"updatedAt":timestamp,"id":""})),
        &encode(json!({"updatedAt":"not-a-date","id":"x"})),
        &encode(json!({"sortBy":"unknown","updatedAt":timestamp,"id":"x"})),
        &encode(json!({"sortBy":"name","id":"x"})),
        &encode(json!({"updatedAt":timestamp,"id":"x","extra":1})),
        &encode(json!({"updatedAt":timestamp,"id":"x\n"})),
        &encode(json!({"updatedAt":"1969-01-01T00:00:00Z","id":"x"})),
    ] {
        assert!(BoardCursor::decode(value).is_err(), "{value}");
    }
}

#[test]
fn owned_board_list_cache_is_user_scoped_and_serializable() {
    let user_a_key = owned_boards_first_page_cache_key("user-a");
    let user_b_key = owned_boards_first_page_cache_key("user-b");
    assert_ne!(user_a_key, user_b_key);

    let page = BoardPage {
        items: Vec::new(),
        next_cursor: None,
    };
    let serialized = serde_json::to_string(&page).unwrap();
    let cached: BoardPage = serde_json::from_str(&serialized).unwrap();
    assert!(cached.items.is_empty());
    assert!(cached.next_cursor.is_none());
}

#[test]
fn starter_elements_remint_ids_and_keep_bindings() {
    let elements = starter_elements();
    let old_ids: Vec<_> = elements.iter().map(|e| e["id"].clone()).collect();
    let new_elements = remint_elements(elements.clone()).unwrap();
    assert_eq!(new_elements.len(), elements.len());
    let new_ids: std::collections::HashSet<_> =
        new_elements.iter().map(|e| e["id"].clone()).collect();
    for element in &new_elements {
        assert!(!old_ids.contains(&element["id"]));
        for reference in [
            &element["containerId"],
            &element["startBinding"]["elementId"],
            &element["endBinding"]["elementId"],
        ] {
            if !reference.is_null() {
                assert!(new_ids.contains(reference));
            }
        }
    }
    let result = remint_elements(vec![
        json!({"id":"shape","type":"rectangle","groupId":"group","frameId":"frame"}),
        json!({"id":"arrow","type":"arrow","groupId":"group","startBinding":{"elementId":"shape"}}),
        json!({"id":"frame","type":"frame"}),
        json!({"id":"label","type":"text","containerId":"shape"}),
        json!({"id":"note","type":"note","link":"#element=shape"}),
        json!({"id":"web","type":"note","link":"https://example.com"}),
        json!({"id":"elsewhere","type":"note","link":"#element=missing"}),
    ])
    .unwrap();
    assert_eq!(
        result[4]["link"],
        json!(format!("#element={}", result[0]["id"].as_str().unwrap()))
    );
    assert_eq!(result[5]["link"], "https://example.com");
    assert_eq!(result[6]["link"], "#element=missing");
    assert_eq!(result[0]["groupId"], result[1]["groupId"]);
    assert_eq!(result[1]["startBinding"]["elementId"], result[0]["id"]);
    assert_eq!(result[3]["containerId"], result[0]["id"]);
    assert_eq!(result[0]["frameId"], result[2]["id"]);
    assert_eq!(result[1]["startBinding"]["elementId"], result[0]["id"]);
}

async fn request(
    app: &Router,
    token: Option<&str>,
    method: &str,
    path: &str,
    body: Option<Value>,
    expected: u16,
) -> Value {
    let mut builder = Request::builder().method(method).uri(path);
    if let Some(token) = token {
        builder = builder.header("cookie", format!("sketchflow_session={token}"));
    }
    let body = match body {
        Some(body) => {
            builder = builder.header("content-type", "application/json");
            Body::from(body.to_string())
        }
        None => Body::empty(),
    };
    let response = app
        .clone()
        .oneshot(builder.body(body).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let bytes = to_bytes(response.into_body(), 4 * 1024 * 1024)
        .await
        .unwrap();
    let value: Value = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| panic!("non-JSON response: {status} for {method} {path}"));
    assert_eq!(status.as_u16(), expected, "{method} {path}: {value}");
    if expected >= 400 {
        assert!(value["error"].is_string(), "{value}");
    }
    value
}

async fn user(db: &PgPool, user_id: &str, plan: &str, expired: bool) {
    sqlx::query("INSERT INTO users(id,name,email,plan,plan_expires_at) VALUES($1,$1,$2,$3,CASE WHEN $4 THEN now()-interval '1 day' ELSE now()+interval '30 days' END)")
        .bind(user_id).bind(format!("{user_id}@test.invalid")).bind(plan).bind(expired).execute(db).await.unwrap();
    crate::workspaces::testing::personal_workspace(db, user_id, plan == "pro" && !expired).await;
}

/// Invites `user` to the workspace at `wp` and accepts as them; returns
/// their membership row.
async fn join_workspace(
    app: &Router,
    owner: &str,
    wp: &str,
    user: &str,
    role: &str,
    user_token: &str,
) -> Value {
    let invite = request(
        app,
        Some(owner),
        "POST",
        &format!("{wp}/invitations"),
        Some(json!({"email":format!("{user}@test.invalid"),"role":role})),
        201,
    )
    .await;
    let token = invite["inviteUrl"]
        .as_str()
        .unwrap()
        .rsplit('/')
        .next()
        .unwrap();
    request(
        app,
        Some(user_token),
        "POST",
        &format!("/api/invitations/{token}/accept"),
        None,
        200,
    )
    .await;
    let detail = request(app, Some(owner), "GET", wp, None, 200).await;
    detail["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|member| member["userId"] == user)
        .unwrap()
        .clone()
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn dashboard_http_flows_and_authorization() {
    let url =
        std::env::var("DASHBOARD_TEST_DATABASE_URL").expect("set DASHBOARD_TEST_DATABASE_URL");
    let options = PgConnectOptions::from_str(&url).unwrap();
    assert!(matches!(
        options.get_host(),
        "127.0.0.1" | "localhost" | "::1"
    ));
    assert!(options.get_database().unwrap().ends_with("_test"));
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let schema = format!("dashboard_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let db = PgPoolOptions::new()
        .max_connections(20)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    crate::workspaces::testing::default_boards_to_personal_workspace(&db).await;
    let config = crate::config::AppConfig::from_env();
    let secret = config.jwt_secret.clone();
    let state = AppState {
        db: db.clone(),
        config: Arc::new(config),
        collaboration: super::super::collaboration::CollaborationHub::default(),
        cache: crate::cache::RedisCache::default(),
        seat_billing: Arc::new(crate::workspaces::testing::RecordingSeatBilling::default()),
        mailer: Arc::new(crate::workspaces::testing::RecordingMailer::default()),
    };
    let app = router()
        .merge(super::super::workspaces::router())
        .merge(super::super::editor::router())
        .merge(super::super::public_links::router())
        .route(
            "/api/boards/{board_id}/snapshot",
            get(super::super::collaboration::snapshot),
        )
        .layer(CookieManagerLayer::new())
        .with_state(state.clone());
    for (user_id, plan, expired) in [
        ("free", "free", false),
        ("guest", "free", false),
        ("other", "free", false),
        ("pro", "pro", false),
        ("admin", "pro", false),
        ("member", "pro", false),
        ("expired", "pro", true),
    ] {
        user(&db, user_id, plan, expired).await;
    }
    let token = |user_id| crate::auth::jwt::issue_token(user_id, &secret, 1).unwrap();
    let free = token("free");
    let guest = token("guest");
    let other = token("other");
    let pro = token("pro");
    let admin_token = token("admin");
    let member_token = token("member");
    let expired = token("expired");
    // A workspace that fell back to Free keeps every board readable but
    // makes all of them read-only.
    sqlx::query(
        "INSERT INTO boards(id,name,owner_id,created_at,updated_at)
         SELECT 'expired-board-'||n,'Expired board','expired',
                '2020-01-01T00:00:00Z'::timestamptz+n*interval '1 minute',
                '2020-01-01T00:00:00Z'::timestamptz+n*interval '1 minute'
         FROM generate_series(1,6) n",
    )
    .execute(&db)
    .await
    .unwrap();
    {
        let mut tx = db.begin().await.unwrap();
        crate::workspaces::lifecycle::lock_boards_beyond_free_limit(&mut tx, "pwexpired")
            .await
            .unwrap();
        tx.commit().await.unwrap();
    }
    let expired_boards = request(
        &app,
        Some(&expired),
        "GET",
        "/api/boards?scope=owned",
        None,
        200,
    )
    .await;
    // Free workspaces are read-only: every board is locked.
    for (number, locked) in [(1, true), (3, true), (4, true), (6, true)] {
        let board = expired_boards["items"]
            .as_array()
            .unwrap()
            .iter()
            .find(|board| board["id"] == format!("expired-board-{number}"))
            .unwrap();
        assert_eq!(board["locked"], locked);
    }
    // Locked boards stay readable but can't be edited.
    request(
        &app,
        Some(&expired),
        "GET",
        "/api/boards/expired-board-1",
        None,
        200,
    )
    .await;
    // The editor opens it read-only: its detail says it's locked.
    let detail = request(
        &app,
        Some(&expired),
        "GET",
        "/api/boards/expired-board-1/detail",
        None,
        200,
    )
    .await;
    assert_eq!(detail["locked"], true);
    let blocked = request(
        &app,
        Some(&expired),
        "PATCH",
        "/api/boards/expired-board-1",
        Some(json!({"name":"Renamed"})),
        403,
    )
    .await;
    assert_eq!(blocked["code"], "BOARD_LOCKED_BY_PLAN");
    // Free workspaces can't create boards at all.
    let capped = request(
        &app,
        Some(&expired),
        "POST",
        "/api/boards",
        Some(json!({"name":"One too many"})),
        402,
    )
    .await;
    assert_eq!(capped["code"], "UPGRADE_REQUIRED");
    sqlx::query(
        "INSERT INTO board_members(id,board_id,user_id,role)
         VALUES('expired-board-collaborator','expired-board-6','member','VIEWER')",
    )
    .execute(&db)
    .await
    .unwrap();
    request(
        &app,
        Some(&member_token),
        "GET",
        "/api/boards/expired-board-6",
        None,
        200,
    )
    .await;
    for query in [
        "limit=0",
        "limit=101",
        "limit=-1",
        "limit=abc",
        "limit=1.5",
        "sortBy=invalid",
        "cursor=invalid",
        "cursor=",
    ] {
        request(
            &app,
            Some(&pro),
            "GET",
            &format!("/api/boards?{query}"),
            None,
            400,
        )
        .await;
    }
    let page_owner = "pageowner";
    user(&db, page_owner, "pro", false).await;
    let page_token = token(page_owner);
    sqlx::query("INSERT INTO boards(id,name,owner_id,updated_at)
        SELECT 'page-'||lpad(n::text,3,'0'),'Paging board',$1,'2026-10-24T09:00:00.123456Z'::timestamptz FROM generate_series(1,25) n")
        .bind(page_owner).execute(&db).await.unwrap();
    sqlx::query("INSERT INTO boards(id,name,owner_id,updated_at) VALUES('page-private','Paging board','other','2026-10-24T09:00:00.123456Z')")
        .execute(&db).await.unwrap();
    let first = request(&app, Some(&page_token), "GET", "/api/boards", None, 200).await;
    assert_eq!(first["items"].as_array().unwrap().len(), 12);
    assert_eq!(first["items"][0]["id"], "page-025");
    assert_eq!(first["items"][0]["ownerName"], page_owner);
    let second = request(
        &app,
        Some(&page_token),
        "GET",
        &format!(
            "/api/boards?cursor={}",
            first["nextCursor"].as_str().unwrap()
        ),
        None,
        200,
    )
    .await;
    assert_eq!(second["items"].as_array().unwrap().len(), 12);
    assert_eq!(second["items"][0]["id"], "page-013");
    let third = request(
        &app,
        Some(&page_token),
        "GET",
        &format!(
            "/api/boards?cursor={}",
            second["nextCursor"].as_str().unwrap()
        ),
        None,
        200,
    )
    .await;
    assert_eq!(third["items"].as_array().unwrap().len(), 1);
    assert_eq!(third["items"][0]["id"], "page-001");
    assert!(third["nextCursor"].is_null());
    let mut seen = std::collections::HashSet::new();
    for page in [&first, &second, &third] {
        for board in page["items"].as_array().unwrap() {
            assert!(seen.insert(board["id"].as_str().unwrap()));
        }
    }
    assert_eq!(seen.len(), 25);
    let sort_owner = "sortowner";
    user(&db, sort_owner, "pro", false).await;
    let sort_token = token(sort_owner);
    sqlx::query(
        "INSERT INTO boards(id,name,owner_id) VALUES
         ('sort-alpha','alpha',$1),('sort-beta','Beta',$1),('sort-zulu','Zulu',$1)",
    )
    .bind(sort_owner)
    .execute(&db)
    .await
    .unwrap();
    let name_first = request(
        &app,
        Some(&sort_token),
        "GET",
        "/api/boards?sortBy=name&limit=2",
        None,
        200,
    )
    .await;
    assert_eq!(name_first["items"][0]["id"], "sort-alpha");
    assert_eq!(name_first["items"][1]["id"], "sort-beta");
    let name_second = request(
        &app,
        Some(&sort_token),
        "GET",
        &format!(
            "/api/boards?sortBy=name&limit=2&cursor={}",
            name_first["nextCursor"].as_str().unwrap()
        ),
        None,
        200,
    )
    .await;
    assert_eq!(name_second["items"][0]["id"], "sort-zulu");
    assert!(name_second["nextCursor"].is_null());
    request(
        &app,
        Some(&sort_token),
        "GET",
        &format!(
            "/api/boards?sortBy=updated&cursor={}",
            name_first["nextCursor"].as_str().unwrap()
        ),
        None,
        400,
    )
    .await;
    let filtered = request(
        &app,
        Some(&page_token),
        "GET",
        "/api/boards?limit=1&q=missing",
        None,
        200,
    )
    .await;
    assert!(filtered["items"].as_array().unwrap().is_empty());
    assert!(filtered["nextCursor"].is_null());
    let all = request(
        &app,
        Some(&page_token),
        "GET",
        "/api/boards?limit=100",
        None,
        200,
    )
    .await;
    assert_eq!(all["items"].as_array().unwrap().len(), 25);
    assert!(all["nextCursor"].is_null());
    sqlx::query("UPDATE users SET name=NULL WHERE id=$1")
        .bind(page_owner)
        .execute(&db)
        .await
        .unwrap();
    let nullable = request(
        &app,
        Some(&page_token),
        "GET",
        "/api/boards?limit=1",
        None,
        200,
    )
    .await;
    assert!(nullable["items"][0]["ownerName"].is_null());
    sqlx::query(
        "INSERT INTO board_members(id,board_id,user_id,role)
        SELECT 'shared-'||id,id,'guest','VIEWER' FROM boards WHERE owner_id=$1",
    )
    .bind(page_owner)
    .execute(&db)
    .await
    .unwrap();
    let shared_page = request(
        &app,
        Some(&guest),
        "GET",
        "/api/boards?scope=shared&limit=2&q=Paging",
        None,
        200,
    )
    .await;
    assert_eq!(shared_page["items"][0]["id"], "page-025");
    assert_eq!(shared_page["items"][0]["role"], "VIEWER");
    let shared_next = request(
        &app,
        Some(&guest),
        "GET",
        &format!(
            "/api/boards?scope=shared&limit=2&q=Paging&cursor={}",
            shared_page["nextCursor"].as_str().unwrap()
        ),
        None,
        200,
    )
    .await;
    assert_eq!(shared_next["items"][0]["id"], "page-023");
    let unauthorized_cursor = request(
        &app,
        Some(&free),
        "GET",
        &format!(
            "/api/boards?scope=shared&cursor={}",
            shared_page["nextCursor"].as_str().unwrap()
        ),
        None,
        200,
    )
    .await;
    assert!(unauthorized_cursor["items"].as_array().unwrap().is_empty());
    request(&app, None, "GET", "/api/dashboard", None, 401).await;
    request(&app, Some("invalid"), "GET", "/api/boards", None, 401).await;
    let caps = request(&app, Some(&free), "GET", "/api/dashboard", None, 200).await;
    assert_eq!(caps["capabilities"]["maxOwnedBoards"], 0);
    assert_eq!(caps["capabilities"]["canCreateBoard"], false);
    request(
        &app,
        Some(&free),
        "GET",
        "/api/boards?scope=invalid",
        None,
        400,
    )
    .await;
    // Free workspaces can't be created any more: every workspace is paid.
    for session in [&free, &expired] {
        let refused = request(
            &app,
            Some(session),
            "POST",
            "/api/workspaces",
            Some(json!({"name":"Team"})),
            410,
        )
        .await;
        assert_eq!(refused["code"], "WORKSPACE_PAYMENT_REQUIRED");
    }
    // A Free workspace is read-only: no new boards.
    let refused = request(
        &app,
        Some(&free),
        "POST",
        "/api/boards",
        Some(json!({"name":"Alpha % board"})),
        402,
    )
    .await;
    assert_eq!(refused["code"], "UPGRADE_REQUIRED");
    // The sharing flows below need a board in this workspace: make it on Pro,
    // then set the plan back to Free so the Free limits further down apply.
    // (Only a real downgrade locks boards, so this one stays editable.)
    set_plan(&db, "pwfree", "PRO").await;
    let board = request(
        &app,
        Some(&free),
        "POST",
        "/api/boards",
        Some(json!({"name":"Alpha % board"})),
        201,
    )
    .await;
    set_plan(&db, "pwfree", "FREE").await;
    let board_id = board["id"].as_str().unwrap();
    assert_eq!(board["role"], "OWNER");
    // Every board belongs to a workspace: here, the creator's personal one.
    assert_eq!(board["workspaceId"], "pwfree");
    let path = format!("/api/boards/{board_id}");
    request(&app, Some(&other), "GET", &path, None, 404).await;
    request(
        &app,
        Some(&free),
        "PATCH",
        &path,
        Some(json!({"name":"Alpha board"})),
        200,
    )
    .await;
    let board_member = request(
        &app,
        Some(&free),
        "POST",
        &format!("{path}/members"),
        Some(json!({"email":" GUEST@test.invalid ","role":"VIEWER"})),
        201,
    )
    .await;
    let member_id = board_member["id"].as_str().unwrap();
    assert_eq!(board_member["userId"], "guest");
    request(
        &app,
        Some(&free),
        "POST",
        &format!("{path}/members"),
        Some(json!({"email":"guest@test.invalid","role":"VIEWER"})),
        409,
    )
    .await;
    request(
        &app,
        Some(&free),
        "POST",
        &format!("{path}/members"),
        Some(json!({"email":"other@test.invalid","role":"EDITOR"})),
        403,
    )
    .await;
    request(
        &app,
        Some(&guest),
        "PATCH",
        &path,
        Some(json!({"name":"attack"})),
        403,
    )
    .await;
    request(&app, Some(&guest), "DELETE", &path, None, 403).await;
    request(
        &app,
        Some(&guest),
        "POST",
        &format!("{path}/members"),
        Some(json!({"email":"other@test.invalid","role":"EDITOR"})),
        403,
    )
    .await;
    let shared = request(
        &app,
        Some(&guest),
        "GET",
        "/api/boards?scope=shared&q=Alpha",
        None,
        200,
    )
    .await;
    assert_eq!(shared["items"].as_array().unwrap().len(), 1);
    let favorites_before = request(&app, Some(&guest), "GET", "/api/dashboard", None, 200).await
        ["counts"]["favorites"]
        .as_i64()
        .unwrap();
    request(
        &app,
        Some(&guest),
        "PUT",
        &format!("{path}/favorite"),
        None,
        200,
    )
    .await;
    let favorites = request(
        &app,
        Some(&guest),
        "GET",
        "/api/boards?scope=favorites&q=Alpha",
        None,
        200,
    )
    .await;
    assert_eq!(favorites["items"].as_array().unwrap().len(), 1);
    assert_eq!(favorites["items"][0]["isFavorite"], true);
    let favorites_after = request(&app, Some(&guest), "GET", "/api/dashboard", None, 200).await
        ["counts"]["favorites"]
        .as_i64()
        .unwrap();
    assert_eq!(favorites_after, favorites_before + 1);
    request(
        &app,
        Some(&guest),
        "DELETE",
        &format!("{path}/favorite"),
        None,
        200,
    )
    .await;
    let favorites_after_removal = request(&app, Some(&guest), "GET", "/api/dashboard", None, 200)
        .await["counts"]["favorites"]
        .as_i64()
        .unwrap();
    assert_eq!(favorites_after_removal, favorites_before);
    request(&app, Some(&free), "GET", "/api/collections", None, 402).await;
    request(&app, Some(&expired), "GET", "/api/collections", None, 402).await;
    let collection = request(
        &app,
        Some(&pro),
        "POST",
        "/api/collections",
        Some(json!({"name":"Research"})),
        201,
    )
    .await;
    assert_eq!(collection["name"], "Research");
    let collection_id = collection["id"].as_str().unwrap();
    let pro_board = request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"name":"Pro canvas"})),
        201,
    )
    .await;
    let pro_board_id = pro_board["id"].as_str().unwrap();
    let collection_path = format!("/api/collections/{collection_id}");
    let collection_board_path = format!("{collection_path}/boards/{pro_board_id}");
    request(&app, Some(&pro), "PUT", &collection_board_path, None, 200).await;
    let collection_boards = request(
        &app,
        Some(&pro),
        "GET",
        &format!("/api/boards?collectionId={collection_id}"),
        None,
        200,
    )
    .await;
    assert_eq!(collection_boards["items"].as_array().unwrap().len(), 1);
    assert_eq!(collection_boards["items"][0]["id"], pro_board_id);
    request(
        &app,
        Some(&admin_token),
        "GET",
        &format!("/api/boards?collectionId={collection_id}"),
        None,
        404,
    )
    .await;
    request(
        &app,
        Some(&expired),
        "POST",
        "/api/collections",
        Some(json!({"name":"Locked"})),
        402,
    )
    .await;
    request(&app, Some(&pro), "DELETE", &collection_path, None, 200).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM boards WHERE id=$1")
            .bind(pro_board_id)
            .fetch_one(&db)
            .await
            .unwrap(),
        1
    );
    let owner_members = request(
        &app,
        Some(&free),
        "GET",
        &format!("{path}/members"),
        None,
        200,
    )
    .await;
    let owner_member = owner_members["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "OWNER")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    request(
        &app,
        Some(&free),
        "DELETE",
        &format!("{path}/members/{owner_member}"),
        None,
        403,
    )
    .await;
    request(
        &app,
        Some(&free),
        "PATCH",
        &format!("{path}/members/{member_id}"),
        Some(json!({"role":"EDITOR"})),
        200,
    )
    .await;
    request(
        &app,
        Some(&free),
        "PATCH",
        &format!("{path}/members/{member_id}"),
        Some(json!({"role":"OWNER"})),
        400,
    )
    .await;
    request(
        &app,
        Some(&free),
        "DELETE",
        &format!("{path}/members/{member_id}"),
        None,
        200,
    )
    .await;
    request(&app, Some(&guest), "GET", &path, None, 404).await;
    let searches = request(&app, Some(&free), "GET", "/api/boards?q=%25", None, 200).await;
    assert_eq!(searches["items"].as_array().unwrap().len(), 0);
    // Free workspaces are read-only: creating another board is refused.
    request(
        &app,
        Some(&free),
        "POST",
        "/api/boards",
        Some(json!({})),
        402,
    )
    .await;
    let caps = request(&app, Some(&free), "GET", "/api/dashboard", None, 200).await;
    assert_eq!(caps["capabilities"]["ownedBoards"], 1);
    assert_eq!(caps["capabilities"]["canCreateBoard"], false);
    request(
        &app,
        Some(&free),
        "POST",
        &format!("{path}/duplicate"),
        Some(json!({})),
        402,
    )
    .await;

    // Built-ins ship with the UI: the API lists only saved templates and
    // boards start from the elements the UI sends.
    let templates = request(&app, Some(&pro), "GET", "/api/templates", None, 200).await;
    assert!(templates["items"].as_array().unwrap().is_empty());
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"templateId":"builtin:system-design"})),
        404,
    )
    .await;
    let system_design_count = starter_elements().len();
    let from_template = request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"name": "Flowchart", "elements": starter_elements()})),
        201,
    )
    .await;
    assert_eq!(from_template["name"], "Flowchart");
    let template_board_id = from_template["id"].as_str().unwrap();
    let snapshot = request(
        &app,
        Some(&pro),
        "GET",
        &format!("/api/boards/{template_board_id}/snapshot"),
        None,
        200,
    )
    .await;
    assert_eq!(snapshot["revision"], 0);
    assert_eq!(
        snapshot["elements"].as_array().unwrap().len(),
        system_design_count
    );

    let original_ids: std::collections::HashSet<_> = starter_elements()
        .iter()
        .map(|element| element["id"].as_str().unwrap().to_owned())
        .collect();
    assert!(snapshot["elements"]
        .as_array()
        .unwrap()
        .iter()
        .all(|element| !original_ids.contains(element["id"].as_str().unwrap())));
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"templateId": "saved", "elements": []})),
        400,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"elements": [{
            "id": "img", "type": "image", "x": 0, "y": 0, "width": 10, "height": 10
        }]})),
        400,
    )
    .await;

    let duplicate = request(
        &app,
        Some(&pro),
        "POST",
        &format!("/api/boards/{template_board_id}/duplicate"),
        Some(json!({})),
        201,
    )
    .await;
    assert_eq!(duplicate["elementCount"], system_design_count);
    let duplicate_snapshot = request(
        &app,
        Some(&pro),
        "GET",
        &format!("/api/boards/{}/snapshot", duplicate["id"].as_str().unwrap()),
        None,
        200,
    )
    .await;
    assert_ne!(
        duplicate_snapshot["elements"][0]["id"],
        snapshot["elements"][0]["id"]
    );
    let saved = request(
        &app,
        Some(&pro),
        "POST",
        &format!("/api/boards/{template_board_id}/template"),
        Some(json!({"name":"Saved design"})),
        201,
    )
    .await;
    let saved_id = saved["id"].as_str().unwrap();
    request(
        &app,
        Some(&free),
        "POST",
        &format!("{path}/template"),
        Some(json!({"name":"No"})),
        403,
    )
    .await;
    request(
        &app,
        Some(&guest),
        "POST",
        "/api/boards",
        Some(json!({"templateId":saved_id})),
        404,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"templateId":saved_id})),
        201,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/templates",
        Some(json!({"name":"Bad","elements":[{"id":"x","type":"script"}]})),
        400,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/templates",
        Some(json!({"name":"Bad","elements":[],"appState":{}})),
        400,
    )
    .await;
    let imported = request(
        &app,
        Some(&pro),
        "POST",
        "/api/templates",
        Some(json!({"name":"Imported","elements":[{"id":"x","type":"text","text":"Hello"}]})),
        201,
    )
    .await;
    assert_eq!(imported["elementCount"], 1);
    request(
        &app,
        Some(&guest),
        "DELETE",
        &format!("/api/templates/{saved_id}"),
        None,
        404,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "DELETE",
        &format!("/api/templates/{saved_id}"),
        None,
        200,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "DELETE",
        "/api/templates/builtin:flowchart",
        None,
        404,
    )
    .await;

    // A new workspace is paid for first: the checkout saves its name and
    // seats, and the workspace exists only once the payment is confirmed.
    let started = request(
        &app,
        Some(&pro),
        "POST",
        "/api/workspaces/checkout",
        Some(json!({"name":"Our Team","interval":"MONTH","seats":1})),
        201,
    )
    .await;
    let checkout_id = started["checkoutId"].as_str().unwrap().to_string();
    let workspace_id: String =
        sqlx::query_scalar("SELECT workspace_id FROM workspace_checkouts WHERE id=$1")
            .bind(&checkout_id)
            .fetch_one(&db)
            .await
            .unwrap();
    let missing: bool = sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM workspaces WHERE id=$1)")
        .bind(&workspace_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert!(!missing, "no workspace before payment");
    crate::workspaces::billing::apply_checkout_subscription(
        &db,
        &workspace_id,
        crate::workspaces::billing::CheckoutSubscription {
            workspace_id: Some(workspace_id.clone()),
            subscription: json!({
                "id": "sub_team",
                "status": "active",
                "updated_at": chrono::Utc::now().to_rfc3339(),
                "items": [{ "quantity": 1, "price": { "billing_cycle": { "interval": "month" } } }],
                "current_billing_period": {
                    "ends_at": (chrono::Utc::now() + chrono::Duration::days(30)).to_rfc3339()
                }
            }),
            transaction: json!({}),
        },
    )
    .await
    .unwrap();
    let workspace_id = workspace_id.as_str();
    let wp = format!("/api/workspaces/{workspace_id}");
    request(&app, Some(&free), "GET", &wp, None, 404).await;
    request(&app, Some(&admin_token), "GET", &wp, None, 404).await;
    request(
        &app,
        Some(&pro),
        "POST",
        &format!("{wp}/invitations"),
        Some(json!({"email":"member@test.invalid","role":"OWNER"})),
        400,
    )
    .await;
    let admin_member = join_workspace(&app, &pro, &wp, "admin", "ADMIN", &admin_token).await;
    let added = join_workspace(&app, &pro, &wp, "member", "MEMBER", &member_token).await;
    let added_id = added["id"].as_str().unwrap();
    // Each paid join raised the Paddle seat quantity by one.
    let billed: i32 = sqlx::query_scalar("SELECT seat_limit FROM workspaces WHERE id=$1")
        .bind(workspace_id)
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(billed, 3);
    let detail = request(&app, Some(&member_token), "GET", &wp, None, 200).await;
    assert_eq!(detail["members"].as_array().unwrap().len(), 3);
    assert_eq!(detail["role"], "MEMBER");
    let owner_member = detail["members"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["role"] == "OWNER")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    request(
        &app,
        Some(&admin_token),
        "DELETE",
        &format!("{wp}/members/{owner_member}"),
        None,
        403,
    )
    .await;
    request(
        &app,
        Some(&member_token),
        "PATCH",
        &wp,
        Some(json!({"name":"No"})),
        403,
    )
    .await;
    request(
        &app,
        Some(&admin_token),
        "PATCH",
        &wp,
        Some(json!({"name":"Renamed Team"})),
        200,
    )
    .await;
    request(&app, Some(&admin_token), "DELETE", &wp, None, 403).await;
    request(
        &app,
        Some(&admin_token),
        "PATCH",
        &format!("{wp}/members/{added_id}"),
        Some(json!({"role":"ADMIN"})),
        200,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "PATCH",
        &format!("{wp}/members/{added_id}"),
        Some(json!({"role":"MEMBER"})),
        200,
    )
    .await;
    let team_board = request(
        &app,
        Some(&member_token),
        "POST",
        "/api/boards",
        Some(json!({"name":"Team board","workspaceId":workspace_id,"elements":starter_elements()})),
        201,
    )
    .await;
    let team_board_id = team_board["id"].as_str().unwrap();
    let shared_template = request(
        &app,
        Some(&member_token),
        "POST",
        &format!("/api/boards/{team_board_id}/template"),
        Some(json!({"name":"Team flow"})),
        201,
    )
    .await;
    let shared_template_id = shared_template["id"].as_str().unwrap();
    assert_eq!(shared_template["workspaceId"], workspace_id);
    let templates = request(&app, Some(&pro), "GET", "/api/templates", None, 200).await;
    let visible_template = templates["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|template| template["id"] == shared_template_id)
        .unwrap();
    assert_eq!(visible_template["category"], "Workspace: Renamed Team");
    assert_eq!(visible_template["workspaceName"], "Renamed Team");
    assert_eq!(visible_template["canDelete"], true);
    let guest_templates = request(&app, Some(&guest), "GET", "/api/templates", None, 200).await;
    assert!(guest_templates["items"]
        .as_array()
        .unwrap()
        .iter()
        .all(|template| template["id"] != shared_template_id));
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"templateId":shared_template_id})),
        201,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "DELETE",
        &format!("/api/templates/{shared_template_id}"),
        None,
        200,
    )
    .await;
    let workspace_access_board = request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(json!({"name":"Workspace access board","workspaceId":workspace_id})),
        201,
    )
    .await;
    let workspace_access_board_id = workspace_access_board["id"].as_str().unwrap();
    let workspace_access_detail = request(
        &app,
        Some(&member_token),
        "GET",
        &format!("/api/boards/{workspace_access_board_id}/detail"),
        None,
        200,
    )
    .await;
    assert_eq!(workspace_access_detail["workspaceId"], workspace_id);
    request(
        &app,
        Some(&admin_token),
        "GET",
        &format!("/api/boards/{workspace_access_board_id}/detail"),
        None,
        200,
    )
    .await;
    let team_list = request(
        &app,
        Some(&pro),
        "GET",
        &format!("/api/boards?workspaceId={workspace_id}"),
        None,
        200,
    )
    .await;
    // Boards created in the same millisecond have no fixed order: find it.
    let team_entry = team_list["items"]
        .as_array()
        .unwrap()
        .iter()
        .find(|item| item["id"] == team_board_id)
        .unwrap();
    assert_eq!(team_entry["role"], "EDITOR");
    assert_eq!(team_entry["elementCount"], starter_elements().len());
    assert_eq!(team_entry["ownerName"], "member");
    sqlx::query("INSERT INTO boards(id,name,owner_id,workspace_id,updated_at)
        SELECT 'workspace-page-'||lpad(n::text,3,'0'),'Workspace pagination','member',$1,'2026-10-24T09:00:00.123456Z'::timestamptz FROM generate_series(1,3) n")
        .bind(workspace_id).execute(&db).await.unwrap();
    let ws_first = request(
        &app,
        Some(&pro),
        "GET",
        &format!("/api/boards?workspaceId={workspace_id}&limit=2&q=pagination"),
        None,
        200,
    )
    .await;
    assert_eq!(ws_first["items"][0]["id"], "workspace-page-003");
    let ws_second = request(
        &app,
        Some(&pro),
        "GET",
        &format!(
            "/api/boards?workspaceId={workspace_id}&limit=2&q=pagination&cursor={}",
            ws_first["nextCursor"].as_str().unwrap()
        ),
        None,
        200,
    )
    .await;
    assert_eq!(ws_second["items"].as_array().unwrap().len(), 1);
    assert_eq!(ws_second["items"][0]["id"], "workspace-page-001");
    assert!(ws_second["nextCursor"].is_null());
    request(
        &app,
        Some(&page_token),
        "GET",
        &format!(
            "/api/boards?workspaceId={workspace_id}&cursor={}",
            ws_first["nextCursor"].as_str().unwrap()
        ),
        None,
        404,
    )
    .await;
    request(
        &app,
        Some(&free),
        "POST",
        "/api/boards",
        Some(json!({"workspaceId":workspace_id})),
        404,
    )
    .await;
    request(&app, Some(&pro), "POST", &format!("{wp}/leave"), None, 403).await;
    request(
        &app,
        Some(&member_token),
        "POST",
        &format!("{wp}/leave"),
        None,
        200,
    )
    .await;
    request(&app, Some(&member_token), "GET", &wp, None, 404).await;
    request(
        &app,
        Some(&member_token),
        "GET",
        &format!("/api/boards/{workspace_access_board_id}/detail"),
        None,
        404,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "DELETE",
        &format!("{wp}/members/{}", admin_member["id"].as_str().unwrap()),
        None,
        200,
    )
    .await;
    request(
        &app,
        Some(&admin_token),
        "GET",
        &format!("/api/boards/{workspace_access_board_id}/detail"),
        None,
        404,
    )
    .await;
    request(&app, Some(&admin_token), "GET", &wp, None, 404).await;
    // A personal workspace can't be deleted; its boards can.
    let personal = request(
        &app,
        Some(&pro),
        "DELETE",
        "/api/workspaces/pwpro",
        None,
        409,
    )
    .await;
    assert_eq!(
        personal["error"],
        "Your personal workspace can't be deleted. Delete its boards instead."
    );
    // A paying workspace has to stop billing before it can be deleted.
    request(&app, Some(&pro), "DELETE", &wp, None, 409).await;
    request(
        &app,
        Some(&pro),
        "POST",
        &format!("{wp}/billing/cancel"),
        None,
        200,
    )
    .await;
    request(&app, Some(&pro), "DELETE", &wp, None, 200).await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM boards WHERE id=$1")
            .bind(team_board_id)
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
    assert_eq!(
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM board_collaboration_state WHERE board_id=$1"
        )
        .bind(team_board_id)
        .fetch_one(&db)
        .await
        .unwrap(),
        0
    );
    request(
        &app,
        Some(&free),
        "DELETE",
        &format!("/api/trash/{board_id}"),
        None,
        409,
    )
    .await;
    let trash_before = request(&app, Some(&free), "GET", "/api/dashboard", None, 200).await
        ["counts"]["trash"]
        .as_i64()
        .unwrap();
    request(&app, Some(&free), "DELETE", &path, None, 200).await;
    request(
        &app,
        Some(&free),
        "GET",
        &format!("{path}/detail"),
        None,
        404,
    )
    .await;
    let active_after_trash = request(
        &app,
        Some(&free),
        "GET",
        "/api/boards?scope=owned&q=Alpha",
        None,
        200,
    )
    .await;
    assert!(active_after_trash["items"].as_array().unwrap().is_empty());
    let trash = request(
        &app,
        Some(&free),
        "GET",
        "/api/boards?scope=trash&q=Alpha",
        None,
        200,
    )
    .await;
    assert_eq!(trash["items"].as_array().unwrap().len(), 1);
    assert_eq!(trash["items"][0]["id"], board_id);
    let trash_after = request(&app, Some(&free), "GET", "/api/dashboard", None, 200).await
        ["counts"]["trash"]
        .as_i64()
        .unwrap();
    assert_eq!(trash_after, trash_before + 1);
    request(
        &app,
        Some(&admin_token),
        "POST",
        &format!("/api/trash/{board_id}/restore"),
        None,
        403,
    )
    .await;
    request(
        &app,
        Some(&free),
        "POST",
        &format!("/api/trash/{board_id}/restore"),
        None,
        200,
    )
    .await;
    let trash_after_restore = request(&app, Some(&free), "GET", "/api/dashboard", None, 200).await
        ["counts"]["trash"]
        .as_i64()
        .unwrap();
    assert_eq!(trash_after_restore, trash_before);
    request(
        &app,
        Some(&free),
        "GET",
        &format!("{path}/detail"),
        None,
        200,
    )
    .await;
    request(&app, Some(&free), "DELETE", &path, None, 200).await;
    request(
        &app,
        Some(&free),
        "DELETE",
        &format!("/api/trash/{board_id}"),
        None,
        200,
    )
    .await;
    assert_eq!(
        sqlx::query_scalar::<_, i64>("SELECT count(*) FROM boards WHERE id=$1")
            .bind(board_id)
            .fetch_one(&db)
            .await
            .unwrap(),
        0
    );
    // Deleting boards doesn't make room: Free workspaces stay read-only.
    let caps = request(&app, Some(&free), "GET", "/api/dashboard", None, 200).await;
    assert_eq!(caps["capabilities"]["canCreateBoard"], false);

    sqlx::query(
        "INSERT INTO boards(id,name,owner_id) VALUES
         ('public-board','Public board','pro'),
         ('public-free-board','Free board','free')",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO board_members(id,board_id,user_id,role)
         VALUES('public-editor','public-board','guest','EDITOR')",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO board_elements(id,board_id,element_id,type,data)
         VALUES('public-element-row','public-board','public-element','rectangle',
                '{\"id\":\"public-element\",\"type\":\"rectangle\"}'::jsonb)",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO board_comments(id,board_id,author_id,body,x,y)
         VALUES('public-comment','public-board','guest','Read-only note',4,8)",
    )
    .execute(&db)
    .await
    .unwrap();
    sqlx::query(
        "INSERT INTO comment_reactions(id,comment_id,user_id,emoji) VALUES
         ('public-reaction-1','public-comment','guest','👍'),
         ('public-reaction-2','public-comment','pro','👍')",
    )
    .execute(&db)
    .await
    .unwrap();
    request(
        &app,
        None,
        "GET",
        "/api/boards/public-board/public-link",
        None,
        401,
    )
    .await;
    request(
        &app,
        Some(&guest),
        "PUT",
        "/api/boards/public-board/public-link",
        None,
        403,
    )
    .await;
    request(
        &app,
        Some(&free),
        "PUT",
        "/api/boards/public-free-board/public-link",
        None,
        402,
    )
    .await;
    let disabled = request(
        &app,
        Some(&pro),
        "GET",
        "/api/boards/public-board/public-link",
        None,
        200,
    )
    .await;
    assert_eq!(disabled["enabled"], false);
    let enabled = request(
        &app,
        Some(&pro),
        "PUT",
        "/api/boards/public-board/public-link",
        None,
        200,
    )
    .await;
    assert_eq!(enabled["enabled"], true);
    let public_token = enabled["token"].as_str().unwrap();
    assert_eq!(public_token.len(), 43);
    let public_path = format!("/api/public/boards/public-board/{public_token}");
    let public_board = request(&app, None, "GET", &public_path, None, 200).await;
    assert_eq!(public_board["name"], "Public board");
    assert_eq!(public_board["elements"][0]["id"], "public-element");
    assert!(public_board.get("presentation").is_none());
    let public_comment = &public_board["comments"][0];
    assert_eq!(public_comment["body"], "Read-only note");
    assert_eq!(public_comment["authorName"], "guest");
    assert_eq!(public_comment["reactions"][0]["count"], 2);
    assert!(public_comment.get("authorId").is_none());
    request(
        &app,
        Some(&pro),
        "DELETE",
        "/api/boards/public-board/public-link",
        None,
        200,
    )
    .await;
    request(&app, None, "GET", &public_path, None, 404).await;

    db.close().await;
    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
    admin.close().await;
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn workspace_activity_shows_who_did_what() {
    use crate::workspaces::{integration_tests as it, testing};

    let db = it::test_db().await;
    for name in ["ana", "ben", "gus", "eve"] {
        it::user(&db, name).await;
    }
    it::pro_workspace(&db, "acme", "ana", 5, "MONTH").await;
    it::add_member(&db, "acme", "gus", "GUEST").await;
    let state = it::state(
        &db,
        &testing::RecordingSeatBilling::default(),
        &testing::RecordingMailer::default(),
    );
    let secret = state.config.jwt_secret.clone();
    let app = router()
        .merge(super::super::workspaces::router())
        .merge(super::super::editor::router())
        .layer(CookieManagerLayer::new())
        .with_state(state);
    let token = |user_id| crate::auth::jwt::issue_token(user_id, &secret, 1).unwrap();
    let (ana, ben, gus, eve) = (token("ana"), token("ben"), token("gus"), token("eve"));
    let feed = "/api/workspaces/acme/activity";

    join_workspace(&app, &ana, "/api/workspaces/acme", "ben", "MEMBER", &ben).await;
    let create = json!({"name":"Roadmap","workspaceId":"acme"});
    let board = request(&app, Some(&ana), "POST", "/api/boards", Some(create), 201).await;
    let path = format!("/api/boards/{}", board["id"].as_str().unwrap());
    let save = |revision: i64| {
        json!({"baseRevision":revision,"clientOperationId":format!("save-{revision}"),
               "presentation":{"frames":[]}})
    };
    let presentation = format!("{path}/presentation");
    // Two saves in a row are one "edited" entry.
    for revision in 0..2 {
        let body = Some(save(revision));
        request(&app, Some(&ben), "PATCH", &presentation, body, 200).await;
    }
    let comment = json!({"body":"Looks good","x":1.0,"y":1.0});
    let comments = format!("{path}/comments");
    request(&app, Some(&gus), "POST", &comments, Some(comment), 200).await;
    for name in ["Plan", "Plan"] {
        let body = Some(json!({ "name": name }));
        request(&app, Some(&ana), "PATCH", &path, body, 200).await;
    }

    // Guests can open every board in the workspace, so they see its activity.
    let page = request(&app, Some(&gus), "GET", feed, None, 200).await;
    let entry = |item: &Value| {
        (
            item["type"].as_str().unwrap().to_string(),
            item["actor"]["name"].as_str().unwrap().to_string(),
        )
    };
    let entries: Vec<_> = page["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(entry)
        .collect();
    assert_eq!(
        entries,
        [
            ("BOARD_RENAMED", "ana"),
            ("BOARD_COMMENTED", "gus"),
            ("BOARD_EDITED", "ben"),
            ("BOARD_CREATED", "ana"),
            ("MEMBER_JOINED", "ben"),
        ]
        .map(|(kind, name)| (kind.to_string(), name.to_string()))
    );
    assert_eq!(page["items"][0]["previousName"], "Roadmap");
    assert_eq!(page["items"][3]["board"]["name"], "Plan");
    assert_eq!(page["items"][3]["board"]["available"], true);
    assert_eq!(page["items"][4]["board"], Value::Null);
    assert_eq!(page["nextCursor"], Value::Null);

    // Pages follow on without gaps or repeats.
    let mut paged = Vec::new();
    let mut cursor = String::new();
    loop {
        let url = format!("{feed}?limit=2{cursor}");
        let page = request(&app, Some(&gus), "GET", &url, None, 200).await;
        paged.extend(page["items"].as_array().unwrap().iter().map(entry));
        match page["nextCursor"].as_str() {
            Some(next) => cursor = format!("&cursor={next}"),
            None => break,
        }
    }
    assert_eq!(paged, entries);

    // An edit over an hour later is a new entry; within the hour it isn't.
    let age = |minutes: i32| {
        sqlx::query(
            "UPDATE workspace_activity SET occurred_at=now()-make_interval(mins=>$1)
             WHERE kind='BOARD_EDITED'",
        )
        .bind(minutes)
        .execute(&db)
    };
    let edits = || async {
        sqlx::query_scalar::<_, i64>(
            "SELECT count(*) FROM workspace_activity WHERE kind='BOARD_EDITED'",
        )
        .fetch_one(&db)
        .await
        .unwrap()
    };
    age(30).await.unwrap();
    request(&app, Some(&ben), "PATCH", &presentation, Some(save(2)), 200).await;
    assert_eq!(edits().await, 1);
    let page = request(&app, Some(&gus), "GET", feed, None, 200).await;
    assert_eq!(page["items"][0]["type"], "BOARD_EDITED");
    age(61).await.unwrap();
    request(&app, Some(&ben), "PATCH", &presentation, Some(save(3)), 200).await;
    assert_eq!(edits().await, 2);

    // Trash and restore are recorded; deleting for good leaves one entry.
    request(&app, Some(&ana), "DELETE", &path, None, 200).await;
    let page = request(&app, Some(&gus), "GET", feed, None, 200).await;
    assert_eq!(page["items"][0]["type"], "BOARD_TRASHED");
    assert_eq!(page["items"][0]["board"]["available"], false);
    let trash = format!("/api/trash/{}", board["id"].as_str().unwrap());
    let restore = format!("{trash}/restore");
    request(&app, Some(&ana), "POST", &restore, None, 200).await;
    let page = request(&app, Some(&gus), "GET", feed, None, 200).await;
    assert_eq!(page["items"][0]["type"], "BOARD_RESTORED");
    request(&app, Some(&ana), "DELETE", &path, None, 200).await;
    request(&app, Some(&ana), "DELETE", &trash, None, 200).await;
    let page = request(&app, Some(&gus), "GET", feed, None, 200).await;
    assert_eq!(page["items"].as_array().unwrap().len(), 2);
    assert_eq!(page["items"][0]["type"], "BOARD_DELETED");
    assert_eq!(page["items"][0]["board"]["id"], Value::Null);
    assert_eq!(page["items"][0]["board"]["name"], "Plan");

    // Only people in the workspace, with a working seat, can read it.
    request(&app, None, "GET", feed, None, 401).await;
    request(&app, Some(&eve), "GET", feed, None, 404).await;
    for bad in ["limit=0", "limit=51", "limit=x", "cursor=nope"] {
        let url = format!("{feed}?{bad}");
        request(&app, Some(&gus), "GET", &url, None, 400).await;
    }
    sqlx::query("UPDATE workspace_members SET seat_status='SUSPENDED_BY_PLAN' WHERE user_id='ben'")
        .execute(&db)
        .await
        .unwrap();
    request(&app, Some(&ben), "GET", feed, None, 403).await;
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn private_collections_stay_in_their_workspace() {
    use crate::workspaces::{integration_tests as it, testing};

    let db = it::test_db().await;
    for name in ["ana", "ben"] {
        it::user(&db, name).await;
    }
    for workspace in ["acme", "globex"] {
        it::pro_workspace(&db, workspace, "ana", 5, "MONTH").await;
        it::add_member(&db, workspace, "ben", "MEMBER").await;
        it::boards(&db, workspace, "ana", 1).await;
    }
    let state = it::state(
        &db,
        &testing::RecordingSeatBilling::default(),
        &testing::RecordingMailer::default(),
    );
    let secret = state.config.jwt_secret.clone();
    let app = router().layer(CookieManagerLayer::new()).with_state(state);
    let ana = crate::auth::jwt::issue_token("ana", &secret, 1).unwrap();
    let ben = crate::auth::jwt::issue_token("ben", &secret, 1).unwrap();
    let call = |token: &str, workspace: &str, method: &str, path: &str, body: Option<Value>| {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header("cookie", format!("sketchflow_session={token}"))
            .header("x-workspace-id", workspace)
            .header("content-type", "application/json")
            .body(body.map_or(Body::empty(), |body| Body::from(body.to_string())))
            .unwrap();
        let app = app.clone();
        async move {
            let response = app.oneshot(request).await.unwrap();
            let status = response.status().as_u16();
            let bytes = to_bytes(response.into_body(), 1024 * 1024).await.unwrap();
            (status, serde_json::from_slice::<Value>(&bytes).unwrap())
        }
    };
    let names = |body: &Value| -> Vec<String> {
        body["items"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item["name"].as_str().unwrap().to_string())
            .collect()
    };

    let research = Some(json!({"name":"Research"}));
    let (status, created) = call(&ana, "acme", "POST", "/api/collections", research).await;
    assert_eq!(status, 201, "{created}");
    let collection = created["id"].as_str().unwrap();

    // Listed in its own workspace only, and only for its owner.
    let list = "/api/collections";
    let (_, body) = call(&ana, "acme", "GET", list, None).await;
    assert_eq!(names(&body), ["Research"]);
    let (_, body) = call(&ana, "globex", "GET", list, None).await;
    assert!(names(&body).is_empty());
    let (_, body) = call(&ben, "acme", "GET", list, None).await;
    assert!(names(&body).is_empty());

    // It takes boards from its workspace, not from another one.
    let put = |board: &str| format!("/api/collections/{collection}/boards/{board}");
    let (status, _) = call(&ana, "acme", "PUT", &put("acme-board-1"), None).await;
    assert_eq!(status, 200);
    let (status, body) = call(&ana, "acme", "PUT", &put("globex-board-1"), None).await;
    assert_eq!(status, 400);
    assert!(body["error"]
        .as_str()
        .unwrap()
        .contains("another workspace"));

    let boards = format!("/api/boards?collectionId={collection}");
    let (status, body) = call(&ana, "acme", "GET", &boards, None).await;
    assert_eq!((status, names(&body)), (200, vec!["Board 1".to_string()]));
    let (status, _) = call(&ana, "globex", "GET", &boards, None).await;
    assert_eq!(status, 404);

    // The collection's own workspace must be on Pro, wherever the user is.
    sqlx::query("UPDATE workspaces SET plan_tier='FREE' WHERE id='acme'")
        .execute(&db)
        .await
        .unwrap();
    let (status, _) = call(&ana, "globex", "DELETE", &put("acme-board-1"), None).await;
    assert_eq!(status, 402);
    let (status, _) = call(&ana, "globex", "GET", list, None).await;
    assert_eq!(status, 200);
}

async fn set_plan(db: &sqlx::PgPool, workspace_id: &str, plan: &str) {
    sqlx::query(
        "UPDATE workspaces SET plan_tier=$2::plan_tier,
            billing_status=CASE WHEN $2='PRO' THEN 'ACTIVE' ELSE 'CANCELED' END::workspace_billing_status
         WHERE id=$1",
    )
    .bind(workspace_id)
    .bind(plan)
    .execute(db)
    .await
    .unwrap();
}

#[tokio::test]
#[ignore = "requires explicit loopback DASHBOARD_TEST_DATABASE_URL ending in _test"]
async fn drawing_library_follows_the_board_plan() {
    let url =
        std::env::var("DASHBOARD_TEST_DATABASE_URL").expect("set DASHBOARD_TEST_DATABASE_URL");
    let options = PgConnectOptions::from_str(&url).unwrap();
    assert!(matches!(
        options.get_host(),
        "127.0.0.1" | "localhost" | "::1"
    ));
    assert!(options.get_database().unwrap().ends_with("_test"));
    let admin = PgPoolOptions::new()
        .max_connections(2)
        .connect_with(options.clone())
        .await
        .unwrap();
    let schema = format!("library_test_{}", uuid::Uuid::new_v4().simple());
    sqlx::query(&format!("CREATE SCHEMA {schema}"))
        .execute(&admin)
        .await
        .unwrap();
    let db = PgPoolOptions::new()
        .max_connections(10)
        .connect_with(options.options([("search_path", schema.as_str())]))
        .await
        .unwrap();
    sqlx::migrate!("./migrations").run(&db).await.unwrap();
    let config = crate::config::AppConfig::from_env();
    let secret = config.jwt_secret.clone();
    let state = AppState {
        db: db.clone(),
        config: Arc::new(config),
        collaboration: super::super::collaboration::CollaborationHub::default(),
        cache: crate::cache::RedisCache::default(),
        seat_billing: Arc::new(crate::workspaces::testing::RecordingSeatBilling::default()),
        mailer: Arc::new(crate::workspaces::testing::RecordingMailer::default()),
    };
    let app = router()
        .merge(super::super::library::router())
        .layer(CookieManagerLayer::new())
        .with_state(state);
    for (user_id, plan) in [("pro", "pro"), ("free", "free"), ("other", "free")] {
        user(&db, user_id, plan, false).await;
    }
    let token = |user_id| crate::auth::jwt::issue_token(user_id, &secret, 1).unwrap();
    let (pro, free, other) = (token("pro"), token("free"), token("other"));
    let new_board = |name: &'static str| json!({ "name": name });
    let pro_board = request(
        &app,
        Some(&pro),
        "POST",
        "/api/boards",
        Some(new_board("Pro")),
        201,
    )
    .await;
    let pro_board = pro_board["id"].as_str().unwrap().to_owned();
    set_plan(&db, "pwfree", "PRO").await;
    let free_board = request(
        &app,
        Some(&free),
        "POST",
        "/api/boards",
        Some(new_board("Free")),
        201,
    )
    .await;
    let free_board = free_board["id"].as_str().unwrap().to_owned();
    set_plan(&db, "pwfree", "FREE").await;
    let shape = |id: &str| {
        json!({
            "id": id, "type": "rectangle", "x": 10, "y": 10, "width": 120, "height": 80,
            "rotation": 0, "strokeColor": "#1e1e1e", "backgroundColor": "transparent",
            "strokeWidth": 2, "opacity": 1, "fillStyle": "none", "strokeStyle": "solid",
            "roughness": 1, "seed": 3, "groupId": null, "zIndex": 1, "locked": false
        })
    };

    // Everyone starts empty.
    let empty = request(&app, Some(&pro), "GET", "/api/library", None, 200).await;
    assert_eq!(empty["items"], json!([]));

    // On a Pro board the item is saved to the account.
    let saved = request(
        &app,
        Some(&pro),
        "POST",
        "/api/library",
        Some(json!({"boardId": pro_board, "name": " Server rack ", "elements": [shape("a")]})),
        200,
    )
    .await;
    assert_eq!(saved["name"], "Server rack");
    let item_id = saved["id"].as_str().unwrap().to_owned();

    // Someone without access to the board can't use it to save.
    request(
        &app,
        Some(&other),
        "POST",
        "/api/library",
        Some(json!({"boardId": pro_board, "name": "Nope", "elements": [shape("a")]})),
        404,
    )
    .await;

    // On a Free board, saving and importing to the account are refused...
    let refused = request(
        &app,
        Some(&free),
        "POST",
        "/api/library",
        Some(json!({"boardId": free_board, "name": "Mine", "elements": [shape("a")]})),
        403,
    )
    .await;
    assert!(refused["error"].as_str().unwrap().contains("browser"));
    request(
        &app,
        Some(&free),
        "POST",
        "/api/library/import",
        Some(json!({"boardId": free_board, "items": [{"name": "Mine", "elements": [shape("a")]}]})),
        403,
    )
    .await;

    // ...until the workspace moves to Pro: then the browser items upload, all
    // at once, keeping their order (last one newest).
    set_plan(&db, "pwfree", "PRO").await;
    let imported = request(
        &app,
        Some(&free),
        "POST",
        "/api/library/import",
        Some(json!({"boardId": free_board, "items": [
            {"name": "Older", "elements": [shape("a")]},
            {"name": "Newer", "elements": [shape("b"), shape("c")]}
        ]})),
        200,
    )
    .await;
    let names: Vec<_> = imported["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|i| i["name"].clone())
        .collect();
    assert_eq!(names, vec![json!("Newer"), json!("Older")]);

    // Back on Free, the account items stay listed, renamable and deletable.
    set_plan(&db, "pwfree", "FREE").await;
    let listed = request(&app, Some(&free), "GET", "/api/library", None, 200).await;
    assert_eq!(listed["items"].as_array().unwrap().len(), 2);
    let older = listed["items"][1]["id"].as_str().unwrap().to_owned();
    let renamed = request(
        &app,
        Some(&free),
        "PATCH",
        &format!("/api/library/{older}"),
        Some(json!({"name": "Renamed"})),
        200,
    )
    .await;
    assert_eq!(renamed["name"], "Renamed");
    request(
        &app,
        Some(&free),
        "DELETE",
        &format!("/api/library/{older}"),
        None,
        200,
    )
    .await;

    // Items are private: nobody else can see, rename or delete them.
    let theirs = request(&app, Some(&other), "GET", "/api/library", None, 200).await;
    assert_eq!(theirs["items"], json!([]));
    request(
        &app,
        Some(&other),
        "PATCH",
        &format!("/api/library/{item_id}"),
        Some(json!({"name": "Mine now"})),
        404,
    )
    .await;
    request(
        &app,
        Some(&other),
        "DELETE",
        &format!("/api/library/{item_id}"),
        None,
        404,
    )
    .await;

    // The library holds MAX_ITEMS; an import that would overflow saves nothing.
    sqlx::query(
        "INSERT INTO library_items(id,user_id,name,elements)
         SELECT 'filler-'||n,'pro','Filler','[]'::jsonb FROM generate_series(2,$1) n",
    )
    .bind(super::super::library::MAX_ITEMS as i32)
    .execute(&db)
    .await
    .unwrap();
    let full = request(
        &app,
        Some(&pro),
        "POST",
        "/api/library",
        Some(json!({"boardId": pro_board, "name": "One more", "elements": [shape("a")]})),
        400,
    )
    .await;
    assert!(full["error"].as_str().unwrap().contains("Delete one"));
    request(
        &app,
        Some(&pro),
        "DELETE",
        &format!("/api/library/{item_id}"),
        None,
        200,
    )
    .await;
    request(
        &app,
        Some(&pro),
        "POST",
        "/api/library/import",
        Some(json!({"boardId": pro_board, "items": [
            {"name": "One", "elements": [shape("a")]},
            {"name": "Two", "elements": [shape("a")]}
        ]})),
        400,
    )
    .await;
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM library_items WHERE user_id='pro'")
        .fetch_one(&db)
        .await
        .unwrap();
    assert_eq!(count, super::super::library::MAX_ITEMS - 1);

    sqlx::query(&format!("DROP SCHEMA {schema} CASCADE"))
        .execute(&admin)
        .await
        .unwrap();
}
