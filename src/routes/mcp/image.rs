//! `add_image`: places a PNG, JPEG, GIF or WebP image on a board, from a
//! public URL or from base64 data.
//!
//! The server fetches agent-supplied URLs, so the fetch is fenced in: http
//! and https on default ports only, every resolved address must be public
//! (no loopback, private, link-local or cloud metadata ranges), connections
//! are pinned to the addresses that were checked, redirects are followed by
//! hand and re-checked, and the body is capped by the plan's image size.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    time::Duration,
};

use base64::{engine::general_purpose::STANDARD, Engine as _};
use reqwest::{
    header::{ACCEPT, LOCATION},
    Url,
};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::{json, Map, Value};

use super::{
    apply_mcp_batch, assign_mcp_identity, base_element, next_z_index, preserved_z_index,
    validate_coordinate, validate_geometry, McpPrincipal, MCP_WRITE_SCOPE,
};
use crate::{
    assets,
    authz::{self, BoardRole},
    billing::limits,
    editor::store,
    error::{AppError, AppResult},
    routes::collaboration,
    state::AppState,
};

const MAX_REDIRECTS: usize = 3;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const FETCH_TIMEOUT: Duration = Duration::from_secs(15);
const DNS_TIMEOUT: Duration = Duration::from_secs(5);
const MAX_IMAGE_DIMENSION: usize = 32_768;
/// Images placed without a size are scaled down to fit this, never up.
const DEFAULT_MAX_SIDE: f64 = 800.0;
const USER_AGENT: &str = "SketchFlow-ImageFetcher/1.0 (+https://sketchflow.online)";

#[derive(Debug, Deserialize, JsonSchema)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub(super) struct AddImageInput {
    board_id: String,
    base_revision: i64,
    client_operation_id: String,
    #[schemars(
        description = "Public http(s) URL of a PNG, JPEG, GIF or WebP image. Give url or data, not both."
    )]
    url: Option<String>,
    #[schemars(
        description = "Base64-encoded PNG, JPEG, GIF or WebP bytes, or a data: URL. Use for local files or generated images. Give url or data, not both."
    )]
    data: Option<String>,
    #[schemars(description = "Left edge in canvas world coordinates.")]
    x: f64,
    #[schemars(description = "Top edge in canvas world coordinates.")]
    y: f64,
    #[schemars(
        description = "Display width. Give only width or only height to keep the aspect ratio; omit both to fit within 800x800."
    )]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    width: Option<f64>,
    #[schemars(description = "Display height.")]
    #[serde(default, deserialize_with = "super::lenient_f64")]
    height: Option<f64>,
}

pub(super) async fn add_image(
    app: &AppState,
    principal: &McpPrincipal,
    input: AddImageInput,
) -> AppResult<Value> {
    if !principal.has_scope(MCP_WRITE_SCOPE) {
        return Err(AppError::Forbidden(
            "This authorization does not include boards:write.".into(),
        ));
    }
    let access = authz::require_board_role(
        &app.db,
        &input.board_id,
        &principal.user_id,
        BoardRole::Editor,
    )
    .await?;
    store::validate_client_operation_id(&input.client_operation_id)?;
    validate_coordinate(input.x)?;
    validate_coordinate(input.y)?;
    for size in [input.width, input.height].into_iter().flatten() {
        if !size.is_finite() || size <= 0.0 {
            return Err(AppError::BadRequest(
                "Image width and height must be positive.".into(),
            ));
        }
    }
    let source = match (input.url.as_deref(), input.data.as_deref()) {
        (Some(url), None) => Source::Url(url),
        (None, Some(data)) => Source::Data(data),
        _ => {
            return Err(AppError::BadRequest(
                "Give either url or data for the image.".into(),
            ))
        }
    };

    let snapshot = collaboration::load_snapshot(app, &input.board_id).await?;
    // A retried call whose image is already on the board is answered from the
    // board, without fetching and storing the image a second time.
    let mut probe = Map::new();
    assign_mcp_identity(&mut probe, &input.client_operation_id, 0);
    let element_id = probe["id"].as_str().unwrap_or_default().to_owned();
    if snapshot
        .elements
        .iter()
        .any(|element| element["id"].as_str() == Some(element_id.as_str()))
    {
        return Ok(json!({
            "boardId": input.board_id,
            "operationId": input.client_operation_id,
            "revision": snapshot.revision,
            "upsertedIds": [element_id],
            "deletedIds": [],
            "replayed": true,
        }));
    }

    // Image limits follow the board owner's plan, as browser uploads do.
    let owner_is_pro = store::owner_is_pro(&app.db, &access.owner_id).await?;
    let image_count = snapshot
        .elements
        .iter()
        .filter(|element| element["type"] == "image")
        .count() as i64;
    let count_cap = limits::image_count_cap(owner_is_pro);
    if image_count >= count_cap {
        return Err(AppError::BadRequest(if owner_is_pro {
            format!("Pro plan allows {count_cap} images per board.")
        } else {
            limits::IMAGE_COUNT_MESSAGE.to_string()
        }));
    }
    let max_bytes = limits::image_byte_cap(owner_is_pro).min(limits::PRO_MAX_IMAGE_BYTES) as usize;
    let too_large = || AppError::PayloadTooLarge(limits::image_size_message(owner_is_pro).into());

    let bytes = match source {
        Source::Url(url) => fetch_image(url, max_bytes)
            .await
            .map_err(|error| match error {
                FetchError::TooLarge => too_large(),
                FetchError::Rejected(message) => AppError::BadRequest(message),
            })?,
        Source::Data(data) => decode_data(data, max_bytes).map_err(|error| match error {
            FetchError::TooLarge => too_large(),
            FetchError::Rejected(message) => AppError::BadRequest(message),
        })?,
    };
    let image = inspect_image(&bytes)?;
    let (width, height) = display_size(
        image.width as f64,
        image.height as f64,
        input.width,
        input.height,
    );
    validate_geometry(input.x, input.y, width, height)?;

    let asset = assets::save_asset(
        &app.db,
        &app.config,
        &bytes,
        image.mime_type,
        image.width as i32,
        image.height as i32,
    )
    .await?;
    // Tie the asset to the board so only board members can read it, and so
    // the cleanup job removes it if the element below is never saved.
    sqlx::query(
        "UPDATE assets SET owner_id = $2, board_id = $3, completed_at = now() WHERE id = $1",
    )
    .bind(&asset.id)
    .bind(&principal.user_id)
    .bind(&input.board_id)
    .execute(&app.db)
    .await?;

    let mut element = base_element(
        "image",
        input.x,
        input.y,
        width,
        height,
        next_z_index(&snapshot.elements),
    );
    assign_mcp_identity(&mut element, &input.client_operation_id, 0);
    if let Some(z_index) = preserved_z_index(&snapshot.elements, &element) {
        element.insert("zIndex".into(), json!(z_index));
    }
    // Match the editor's image defaults: no border or fill.
    element.insert("strokeWidth".into(), json!(0));
    element.insert("backgroundColor".into(), json!("transparent"));
    element.insert("fillStyle".into(), json!("none"));
    element.insert("assetId".into(), json!(asset.id));
    element.insert("mimeType".into(), json!(image.mime_type));
    element.insert("naturalWidth".into(), json!(image.width));
    element.insert("naturalHeight".into(), json!(image.height));
    let mut upserts = vec![Value::Object(element)];
    super::frames::attach_new(&snapshot.elements, &mut upserts);
    let mut result = apply_mcp_batch(
        app,
        principal,
        &input.board_id,
        "add_image",
        &input.client_operation_id,
        input.base_revision,
        upserts,
        Vec::new(),
    )
    .await?;
    result["image"] = json!({
        "mimeType": image.mime_type,
        "naturalWidth": image.width,
        "naturalHeight": image.height,
        "width": width,
        "height": height,
    });
    Ok(result)
}

enum Source<'a> {
    Url(&'a str),
    Data(&'a str),
}

#[derive(Debug)]
enum FetchError {
    TooLarge,
    Rejected(String),
}

fn rejected(message: impl Into<String>) -> FetchError {
    FetchError::Rejected(message.into())
}

#[derive(Debug, PartialEq)]
struct ImageInfo {
    mime_type: &'static str,
    width: usize,
    height: usize,
}

/// Checks the bytes really are a supported image and reads its size.
fn inspect_image(bytes: &[u8]) -> AppResult<ImageInfo> {
    let mime_type = assets::sniff_image_mime(bytes).ok_or_else(|| {
        AppError::BadRequest("Only PNG, JPEG, GIF and WebP images are supported.".into())
    })?;
    let size = imagesize::blob_size(bytes)
        .map_err(|_| AppError::BadRequest("Could not read the image's dimensions.".into()))?;
    if size.width == 0
        || size.height == 0
        || size.width > MAX_IMAGE_DIMENSION
        || size.height > MAX_IMAGE_DIMENSION
    {
        return Err(AppError::BadRequest(format!(
            "Images must be between 1 and {MAX_IMAGE_DIMENSION} pixels on each side."
        )));
    }
    Ok(ImageInfo {
        mime_type,
        width: size.width,
        height: size.height,
    })
}

/// The size to show the image at: as given, completed from the aspect ratio,
/// or the natural size scaled down to fit `DEFAULT_MAX_SIDE`.
fn display_size(
    natural_width: f64,
    natural_height: f64,
    width: Option<f64>,
    height: Option<f64>,
) -> (f64, f64) {
    match (width, height) {
        (Some(width), Some(height)) => (width, height),
        (Some(width), None) => (width, width * natural_height / natural_width),
        (None, Some(height)) => (height * natural_width / natural_height, height),
        (None, None) => {
            let scale = (DEFAULT_MAX_SIDE / natural_width.max(natural_height)).min(1.0);
            (natural_width * scale, natural_height * scale)
        }
    }
}

fn decode_data(data: &str, max_bytes: usize) -> Result<Vec<u8>, FetchError> {
    let data = data.trim();
    let encoded = match data.strip_prefix("data:") {
        Some(rest) => {
            let (header, payload) = rest
                .split_once(',')
                .ok_or_else(|| rejected("The data: URL has no image data."))?;
            if !header.ends_with(";base64") {
                return Err(rejected("The data: URL must be base64-encoded."));
            }
            payload
        }
        None => data,
    };
    // Base64 is 4 characters per 3 bytes; refuse oversized input before decoding.
    if encoded.len() / 4 * 3 > max_bytes + 3 {
        return Err(FetchError::TooLarge);
    }
    let compact: String = encoded
        .chars()
        .filter(|c| !c.is_ascii_whitespace())
        .collect();
    let bytes = STANDARD
        .decode(compact)
        .map_err(|_| rejected("The image data is not valid base64."))?;
    if bytes.is_empty() {
        return Err(rejected("The image data is empty."));
    }
    if bytes.len() > max_bytes {
        return Err(FetchError::TooLarge);
    }
    Ok(bytes)
}

/// Parses and checks an image URL before any network access.
fn parse_image_url(url: &Url) -> Result<(), FetchError> {
    if !matches!(url.scheme(), "http" | "https") {
        return Err(rejected("Image URLs must start with http:// or https://."));
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(rejected(
            "Image URLs cannot contain a username or password.",
        ));
    }
    if url.host().is_none() {
        return Err(rejected("The image URL has no host."));
    }
    // `port()` is None for the scheme's default port.
    if url.port().is_some() {
        return Err(rejected(
            "Image URLs must use the default port for http or https.",
        ));
    }
    Ok(())
}

/// Resolves the URL's host and returns its addresses, refusing any host that
/// resolves to a non-public address.
async fn public_addresses(url: &Url) -> Result<Vec<SocketAddr>, FetchError> {
    let port = url.port_or_known_default().unwrap_or(443);
    let addrs: Vec<SocketAddr> = match url.host() {
        Some(url::Host::Ipv4(ip)) => vec![SocketAddr::new(IpAddr::V4(ip), port)],
        Some(url::Host::Ipv6(ip)) => vec![SocketAddr::new(IpAddr::V6(ip), port)],
        Some(url::Host::Domain(domain)) => {
            tokio::time::timeout(DNS_TIMEOUT, tokio::net::lookup_host((domain, port)))
                .await
                .map_err(|_| rejected("Looking up the image host timed out."))?
                .map_err(|_| rejected("The image host could not be found."))?
                .collect()
        }
        None => return Err(rejected("The image URL has no host.")),
    };
    if addrs.is_empty() {
        return Err(rejected("The image host could not be found."));
    }
    if addrs.iter().any(|addr| !is_public_ip(addr.ip())) {
        return Err(rejected(
            "Image URLs must point to a public internet address.",
        ));
    }
    Ok(addrs)
}

async fn fetch_image(raw_url: &str, max_bytes: usize) -> Result<Vec<u8>, FetchError> {
    let mut url =
        Url::parse(raw_url.trim()).map_err(|_| rejected("The image URL is not valid."))?;
    for _ in 0..=MAX_REDIRECTS {
        parse_image_url(&url)?;
        let addrs = public_addresses(&url).await?;
        let mut builder = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(FETCH_TIMEOUT)
            .user_agent(USER_AGENT);
        // Connect only to the addresses checked above, so a second DNS
        // answer cannot swap in a private address.
        if let Some(domain) = url.domain() {
            builder = builder.resolve_to_addrs(domain, &addrs);
        }
        let client = builder
            .build()
            .map_err(|_| rejected("Could not prepare the image download."))?;
        let mut response = client
            .get(url.clone())
            .header(ACCEPT, "image/png,image/jpeg,image/webp,image/gif")
            .send()
            .await
            .map_err(|error| {
                rejected(if error.is_timeout() {
                    "Downloading the image timed out."
                } else {
                    "Could not download the image."
                })
            })?;
        let status = response.status();
        if status.is_redirection() {
            let location = response
                .headers()
                .get(LOCATION)
                .and_then(|value| value.to_str().ok())
                .ok_or_else(|| rejected("The image URL redirected without a location."))?;
            url = url
                .join(location)
                .map_err(|_| rejected("The image URL redirected to an invalid address."))?;
            continue;
        }
        if !status.is_success() {
            return Err(rejected(format!(
                "The image URL returned HTTP {}.",
                status.as_u16()
            )));
        }
        if response
            .content_length()
            .is_some_and(|length| length > max_bytes as u64)
        {
            return Err(FetchError::TooLarge);
        }
        let mut bytes = Vec::new();
        while let Some(chunk) = response.chunk().await.map_err(|error| {
            rejected(if error.is_timeout() {
                "Downloading the image timed out."
            } else {
                "The image download was interrupted."
            })
        })? {
            if bytes.len() + chunk.len() > max_bytes {
                return Err(FetchError::TooLarge);
            }
            bytes.extend_from_slice(&chunk);
        }
        return Ok(bytes);
    }
    Err(rejected("The image URL redirected too many times."))
}

/// True only for globally routable unicast addresses.
fn is_public_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_ipv4(ip),
        IpAddr::V6(ip) => {
            if let Some(mapped) = ip.to_ipv4_mapped() {
                return is_public_ipv4(mapped);
            }
            let segments = ip.segments();
            // Global unicast is 2000::/3; everything else (loopback, link-local,
            // unique local, multicast, NAT64, IPv4-compatible) is refused.
            segments[0] & 0xe000 == 0x2000
                // 2001::/23 protocol assignments, including Teredo.
                && !(segments[0] == 0x2001 && segments[1] < 0x0200)
                // 2001:db8::/32 documentation.
                && !(segments[0] == 0x2001 && segments[1] == 0x0db8)
                // 2002::/16 6to4, which embeds an IPv4 address.
                && segments[0] != 0x2002
        }
    }
}

fn is_public_ipv4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(ip.is_unspecified()
        || ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || ip.is_broadcast()
        || ip.is_documentation()
        || ip.is_multicast()
        || a == 0
        || (a == 100 && (64..128).contains(&b)) // 100.64.0.0/10 shared address space
        || (a == 192 && b == 0 && c == 0) // 192.0.0.0/24 protocol assignments
        || (a == 198 && (b == 18 || b == 19)) // 198.18.0.0/15 benchmarking
        || a >= 240) // 240.0.0.0/4 reserved
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mNk+M9QDwADhgGAWjR9awAAAABJRU5ErkJggg==";

    #[test]
    fn private_and_special_addresses_are_refused() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.0",
            "192.0.0.8",
            "198.18.0.1",
            "224.0.0.1",
            "255.255.255.255",
            "240.0.0.1",
            "::1",
            "::",
            "fe80::1",
            "fc00::1",
            "fd12:3456::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "64:ff9b::a9fe:a9fe",
            "2001:db8::1",
            "2001::1",
            "2002:7f00:1::1",
        ] {
            assert!(!is_public_ip(ip.parse().unwrap()), "{ip} should be refused");
        }
        for ip in [
            "93.184.216.34",
            "8.8.8.8",
            "2606:4700::1111",
            "::ffff:8.8.8.8",
        ] {
            assert!(is_public_ip(ip.parse().unwrap()), "{ip} should be allowed");
        }
    }

    #[test]
    fn only_plain_http_urls_on_default_ports_are_allowed() {
        for url in [
            "https://example.com/a.png",
            "http://example.com/a.png",
            "https://example.com:443/a.png",
        ] {
            assert!(parse_image_url(&Url::parse(url).unwrap()).is_ok(), "{url}");
        }
        for url in [
            "file:///etc/passwd",
            "ftp://example.com/a.png",
            "https://user:pass@example.com/a.png",
            "https://example.com:8443/a.png",
            "http://example.com:6379/",
        ] {
            assert!(parse_image_url(&Url::parse(url).unwrap()).is_err(), "{url}");
        }
    }

    #[tokio::test]
    async fn literal_private_hosts_are_refused_before_connecting() {
        for url in [
            "http://127.0.0.1/a.png",
            "http://169.254.169.254/latest/meta-data/",
            "http://[::1]/a.png",
            "http://localhost/a.png",
        ] {
            assert!(
                matches!(fetch_image(url, 1024).await, Err(FetchError::Rejected(_))),
                "{url}"
            );
        }
    }

    #[test]
    fn base64_data_is_decoded_and_checked() {
        let bytes = decode_data(PNG_1X1, 1024).unwrap();
        assert_eq!(
            inspect_image(&bytes).unwrap(),
            ImageInfo {
                mime_type: "image/png",
                width: 1,
                height: 1
            }
        );
        let url = format!("data:image/png;base64,{PNG_1X1}");
        assert_eq!(decode_data(&url, 1024).unwrap(), bytes);
        assert!(matches!(
            decode_data(PNG_1X1, 10),
            Err(FetchError::TooLarge)
        ));
        assert!(decode_data("data:image/svg+xml,<svg/>", 1024).is_err());
        assert!(decode_data("not base64!", 1024).is_err());
        let text = STANDARD.encode(b"<svg xmlns='http://www.w3.org/2000/svg'/>");
        assert!(inspect_image(&decode_data(&text, 1024).unwrap()).is_err());
    }

    #[test]
    fn display_size_keeps_aspect_ratio_and_never_upscales() {
        assert_eq!(display_size(1600.0, 900.0, None, None), (800.0, 450.0));
        assert_eq!(display_size(300.0, 200.0, None, None), (300.0, 200.0));
        assert_eq!(
            display_size(1600.0, 900.0, Some(400.0), None),
            (400.0, 225.0)
        );
        assert_eq!(display_size(1600.0, 900.0, None, Some(90.0)), (160.0, 90.0));
        assert_eq!(
            display_size(1600.0, 900.0, Some(10.0), Some(10.0)),
            (10.0, 10.0)
        );
    }
}
