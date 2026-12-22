//! Translate backend IDs, permissions, and embedded delivery URLs in JSON responses.
use async_trait::async_trait;
use serde_json::Value;
use std::sync::Arc;
use tracing::debug;

use crate::{
    auth::UserAuthorizationService,
    media::MediaStorageService,
    protocol::url::is_id_like,
    servers::storage::Server,
    translation::{
        delivery_urls::DeliveryUrlTranslator,
        field_matcher::{
            DELIVERY_URL_FIELDS, DISABLED_BOOL_FIELDS, MEDIA_ID_ARRAY_FIELDS,
            MEDIA_ID_LIST_PARENT_FIELDS, MEDIA_ID_MAP_KEY_FIELDS, MEDIA_ID_MAP_VALUE_FIELDS,
            MEDIA_ID_NESTED_MAP_KEY_FIELDS, RESPONSE_MEDIA_ID_FIELDS, SERVER_ID_FIELDS,
        },
        json_processor::{JsonProcessingContext, JsonProcessingResult, JsonProcessor},
    },
};

#[derive(Clone)]
pub(crate) struct ResponseProcessor {
    media_storage: Arc<MediaStorageService>,
    user_authorization: Arc<UserAuthorizationService>,
    delivery: DeliveryUrlTranslator,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum PlaylistResponseError {
    #[error("Playlist sharing cannot be represented completely by local users")]
    IncompleteSharing,
    #[error("Invalid playlist sharing response")]
    InvalidSharing,
    #[error(transparent)]
    Database(#[from] sqlx::Error),
}

impl ResponseProcessor {
    pub(crate) fn new(
        media_storage: Arc<MediaStorageService>,
        user_authorization: Arc<UserAuthorizationService>,
    ) -> Self {
        Self {
            delivery: DeliveryUrlTranslator::new(media_storage.clone()),
            media_storage,
            user_authorization,
        }
    }

    async fn virtual_media_id(&self, id: &str, server: &Server) -> anyhow::Result<String> {
        self.media_storage
            .get_or_create_media_mapping(&id.into(), server)
            .await
            .map(|mapping| mapping.virtual_media_id.into_string())
            .map_err(anyhow::Error::from)
    }

    // Never return a partial permission list that a client could save back as
    // a replacement. Either every recipient is translated or the read fails.
    pub(crate) async fn remap_playlist_users(
        &self,
        payload: &mut Value,
        server: &Server,
    ) -> Result<bool, PlaylistResponseError> {
        if let Value::Array(permissions) = payload {
            return self
                .remap_playlist_permission_list(permissions, server)
                .await;
        }
        let mut modified = false;
        let mut has_permission_list = false;
        let object = payload
            .as_object_mut()
            .ok_or(PlaylistResponseError::InvalidSharing)?;
        for (key, value) in object.iter_mut() {
            if key.eq_ignore_ascii_case("Shares") || key.eq_ignore_ascii_case("Users") {
                has_permission_list = true;
                let permissions = value
                    .as_array_mut()
                    .ok_or(PlaylistResponseError::InvalidSharing)?;
                modified |= self
                    .remap_playlist_permission_list(permissions, server)
                    .await?;
            }
        }
        if payload
            .as_object()
            .is_some_and(|object| object.keys().any(|key| key.eq_ignore_ascii_case("UserId")))
        {
            modified |= self.remap_playlist_permission(payload, server).await?;
        } else if !has_permission_list {
            return Err(PlaylistResponseError::InvalidSharing);
        }
        Ok(modified)
    }

    async fn remap_playlist_permission_list(
        &self,
        permissions: &mut [Value],
        server: &Server,
    ) -> Result<bool, PlaylistResponseError> {
        let mut modified = false;
        for permission in permissions {
            modified |= self.remap_playlist_permission(permission, server).await?;
        }
        Ok(modified)
    }

    async fn remap_playlist_permission(
        &self,
        permission: &mut Value,
        server: &Server,
    ) -> Result<bool, PlaylistResponseError> {
        let (_, value) = permission
            .as_object_mut()
            .and_then(|object| {
                object
                    .iter_mut()
                    .find(|(key, _)| key.eq_ignore_ascii_case("UserId"))
            })
            .ok_or(PlaylistResponseError::InvalidSharing)?;
        let original_id = value
            .as_str()
            .ok_or(PlaylistResponseError::InvalidSharing)?;
        let virtual_id = self
            .user_authorization
            .virtual_user_id_for_backend(server.id, original_id)
            .await?
            .ok_or(PlaylistResponseError::IncompleteSharing)?;
        *value = Value::String(virtual_id);
        Ok(true)
    }

    /// Jellyfin Enhanced's bootstrap carries the backend's ID for the caller
    /// as `UserId`, and the client discards the whole payload unless it equals
    /// its own (virtual) ID: "Bootstrap response is for a different user".
    /// Best effort: an ID with no unique local owner is left as it is, which
    /// only costs the client its per-endpoint fallback.
    pub(crate) async fn remap_bootstrap_user(
        &self,
        payload: &mut Value,
        server: &Server,
    ) -> Result<bool, sqlx::Error> {
        let Some((_, value)) = payload.as_object_mut().and_then(|object| {
            object
                .iter_mut()
                .find(|(key, _)| key.eq_ignore_ascii_case("UserId"))
        }) else {
            return Ok(false);
        };
        let Some(original_id) = value.as_str() else {
            return Ok(false);
        };
        match self
            .user_authorization
            .virtual_user_id_for_backend(server.id, original_id)
            .await?
        {
            Some(virtual_id) => {
                *value = Value::String(virtual_id);
                Ok(true)
            }
            None => Ok(false),
        }
    }

    async fn remap_delivery_url(
        &self,
        value: &str,
        context: &ResponseProcessingContext,
    ) -> anyhow::Result<Option<String>> {
        self.delivery
            .translate(value, &context.server, context.proxy_api_key.as_deref())
            .await
    }
}

pub(crate) struct ResponseProcessingContext {
    pub(crate) server: Server,
    pub(crate) proxy_server_id: String,
    pub(crate) proxy_api_key: Option<String>,
    pub(crate) profile: ResponseProcessingProfile,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ResponseProcessingProfile {
    Media,
    BestEffortMedia,
    PlaylistPermissions,
    /// Jellyfin Enhanced's `/JellyfinEnhanced/bootstrap`: media IDs as usual,
    /// plus the payload's top-level `UserId` (see `remap_bootstrap_user`).
    PluginBootstrap,
    /// Any other plugin route (see `PLUGIN_ROUTE_PREFIXES`): media IDs as
    /// usual, but only ID-shaped values are ever minted into mappings.
    PluginMedia,
    Disabled,
}

/// First path segments that belong to Jellyfin plugins rather than Jellyfin.
/// Their payloads reuse `id`/`Id` for their own names and numbers: Enhanced's
/// tag presets (`"id": "cinephile"`) and third-party numeric IDs. Jellyfin's
/// own IDs are always UUID-shaped, so anything else there is not a media ID.
static PLUGIN_ROUTE_PREFIXES: &[&str] = &[
    "JellyfinEnhanced",
    "TranscodeDownloader",
    "PluginPages",
    "IntroSkipper",
    "CustomTabs",
];

impl ResponseProcessingProfile {
    pub(crate) fn for_proxy_request(method: &hyper::Method, path: &str) -> Self {
        let segments = crate::protocol::url::decoded_path_segments(path.trim_end_matches('/'));
        // Files under /web are jellyfin-web's own static assets. Some are JSON
        // -- /web/config.json lists themes as {"name": "Dark", "id": "dark"} --
        // and rewriting their `id` fields virtualizes the theme ids, so the
        // client requests /web/themes/<guid>/theme.css, gets a 404 and renders
        // with no stylesheet at all.
        if segments
            .first()
            .is_some_and(|first| first.eq_ignore_ascii_case("web"))
        {
            return Self::Disabled;
        }
        let permission_read = match segments.as_slice() {
            [tag, _] => tag.eq_ignore_ascii_case("Playlists"),
            [tag, _, users] | [tag, _, users, _] => {
                tag.eq_ignore_ascii_case("Playlists") && users.eq_ignore_ascii_case("Users")
            }
            _ => false,
        };
        if method == hyper::Method::GET && permission_read {
            Self::PlaylistPermissions
        } else if method == hyper::Method::GET && is_plugin_bootstrap(&segments) {
            Self::PluginBootstrap
        } else if segments.first().is_some_and(|first| {
            PLUGIN_ROUTE_PREFIXES
                .iter()
                .any(|prefix| first.eq_ignore_ascii_case(prefix))
        }) {
            Self::PluginMedia
        } else {
            Self::BestEffortMedia
        }
    }

    pub(crate) fn requires_json(self) -> bool {
        matches!(self, Self::PlaylistPermissions)
    }

    /// Plugin payloads may only mint mappings for ID-shaped values.
    pub(crate) fn requires_id_shape(self) -> bool {
        matches!(self, Self::PluginBootstrap | Self::PluginMedia)
    }
}

impl ResponseProcessingContext {
    fn rewrites_media_fields(&self) -> bool {
        matches!(
            self.profile,
            ResponseProcessingProfile::Media
                | ResponseProcessingProfile::BestEffortMedia
                | ResponseProcessingProfile::PlaylistPermissions
                | ResponseProcessingProfile::PluginBootstrap
                | ResponseProcessingProfile::PluginMedia
        )
    }

    fn may_mint(&self, id: &str) -> bool {
        !self.profile.requires_id_shape() || is_id_like(id)
    }
}

#[async_trait]
impl JsonProcessor<ResponseProcessingContext> for ResponseProcessor {
    async fn process(
        &self,
        json_context: &JsonProcessingContext,
        value: &mut Value,
        context: &ResponseProcessingContext,
    ) -> JsonProcessingResult {
        let mut result = JsonProcessingResult::new();

        if context.profile == ResponseProcessingProfile::Disabled {
            return result;
        }

        if context.rewrites_media_fields()
            && json_context.is_array_item
            && (MEDIA_ID_ARRAY_FIELDS.contains(last_segment(&json_context.parent_path))
                || MEDIA_ID_LIST_PARENT_FIELDS.contains(last_segment(&json_context.parent_path)))
        {
            let parent = last_segment(&json_context.parent_path);
            if let Some(id) = value
                .as_str()
                .filter(|id| is_mappable_media_id(parent, id) && context.may_mint(id))
                .map(str::to_string)
            {
                match self.virtual_media_id(&id, &context.server).await {
                    Ok(virtual_id) => {
                        debug!("Replacing response array media ID {} -> {}", id, virtual_id);
                        *value = Value::String(virtual_id);
                        result = result.mark_modified();
                    }
                    Err(e) => result = result.add_cause(e),
                }
            }
            return result;
        }

        if context.rewrites_media_fields() && should_remap_map_value(&json_context.parent_path) {
            if let Some(id) = value
                .as_str()
                .filter(|id| context.may_mint(id))
                .map(str::to_string)
            {
                match self.virtual_media_id(&id, &context.server).await {
                    Ok(virtual_id) => {
                        debug!("Replacing response map media ID {} -> {}", id, virtual_id);
                        *value = Value::String(virtual_id);
                        result = result.mark_modified();
                    }
                    Err(e) => result = result.add_cause(e),
                }
            }
            return result;
        }

        if context.rewrites_media_fields()
            && should_remap_map_key(&json_context.parent_path)
            && is_remappable_map_key(&json_context.parent_path, &json_context.key)
            && context.may_mint(&json_context.key)
        {
            match self
                .virtual_media_id(&json_context.key, &context.server)
                .await
            {
                Ok(virtual_id) => {
                    debug!(
                        "Replacing response map key media ID {} -> {}",
                        json_context.key, virtual_id
                    );
                    result = result.rename_key(virtual_id);
                }
                Err(e) => result = result.add_cause(e),
            }
            return result;
        }

        if context.rewrites_media_fields()
            && RESPONSE_MEDIA_ID_FIELDS.contains(&json_context.key)
            && !is_legacy_unmapped_media_id_field(json_context)
            && !is_plugin_component_group_id(json_context)
        {
            if let Some(id) = value
                .as_str()
                .filter(|id| is_mappable_media_id(&json_context.key, id) && context.may_mint(id))
                .map(str::to_string)
            {
                match self.virtual_media_id(&id, &context.server).await {
                    Ok(virtual_id) => {
                        debug!(
                            "Replacing response media ID {} -> {} for field {}",
                            id, virtual_id, json_context.key
                        );
                        *value = Value::String(virtual_id);
                        result = result.mark_modified();
                    }
                    Err(e) => result = result.add_cause(e),
                }
            }
        } else if DELIVERY_URL_FIELDS.contains(&json_context.key) {
            if let Some(delivery_url) = value.as_str().map(str::to_string) {
                match self.remap_delivery_url(&delivery_url, context).await {
                    Ok(Some(remapped)) => {
                        *value = Value::String(remapped);
                        result = result.mark_modified();
                    }
                    Ok(None) => {}
                    Err(e) => result = result.add_cause(e),
                }
            }
        } else if context.rewrites_media_fields()
            && DISABLED_BOOL_FIELDS.contains(&json_context.key)
        {
            let is_playlist = json_context
                .parent_object
                .as_ref()
                .and_then(|object| object.get("Type"))
                .and_then(Value::as_str)
                .is_some_and(|kind| kind.eq_ignore_ascii_case("Playlist"));
            if value.is_boolean()
                && !(json_context.key.eq_ignore_ascii_case("CanDelete") && is_playlist)
            {
                *value = Value::Bool(false);
                result = result.mark_modified();
            }
        } else if context.rewrites_media_fields()
            && SERVER_ID_FIELDS.contains(&json_context.key)
            && value.is_string()
        {
            *value = Value::String(context.proxy_server_id.clone());
            result = result.mark_modified();
        }

        result
    }
}

/// jellyfin-web fills these fields with its own play-queue keys
/// (`playlistItem0`, `playlistItem1`, ...) rather than server IDs.
/// `virtual_media_id` mints a mapping for any string, so without this check
/// every queue key any client ever used becomes a permanent row in
/// `media_mappings`, shared across all users and devices. Real playlist entry
/// IDs issued by Jellyfin are ID-shaped. Requests are unaffected: an
/// unmapped `playlistItem0` round-trips unchanged.
static CLIENT_QUEUE_KEY_FIELDS: &[&str] = &["PlaylistItemId", "PlaylistItemIds"];

fn is_mappable_media_id(field: &str, id: &str) -> bool {
    !CLIENT_QUEUE_KEY_FIELDS
        .iter()
        .any(|queue_field| queue_field.eq_ignore_ascii_case(field))
        || is_id_like(id)
}

/// Keys of an `Items` map are media IDs only in Jellyfin Enhanced's tag cache;
/// in an ordinary item list the same parent holds field names (`Name`,
/// `Type`, ...), which must never be minted into mappings.
fn is_remappable_map_key(parent_path: &str, key: &str) -> bool {
    !last_segment(parent_path).eq_ignore_ascii_case("Items") || is_id_like(key)
}

fn should_remap_map_value(parent_path: &str) -> bool {
    MEDIA_ID_MAP_VALUE_FIELDS.contains(last_segment(parent_path))
}

fn should_remap_map_key(parent_path: &str) -> bool {
    MEDIA_ID_MAP_KEY_FIELDS.contains(last_segment(parent_path))
        || parent_contains_nested_map_key_field(parent_path)
}

fn parent_contains_nested_map_key_field(parent_path: &str) -> bool {
    let mut seen_nested_map = false;
    for segment in path_segments(parent_path) {
        if MEDIA_ID_NESTED_MAP_KEY_FIELDS.contains(segment) {
            seen_nested_map = true;
            continue;
        }

        if seen_nested_map {
            return true;
        }
    }

    false
}

fn is_legacy_unmapped_media_id_field(json_context: &JsonProcessingContext) -> bool {
    let is_user_data_item_id = json_context.key.eq_ignore_ascii_case("ItemId")
        && path_segments(&json_context.parent_path)
            .any(|segment| segment.eq_ignore_ascii_case("UserData"));
    let is_media_source_etag = json_context.key.eq_ignore_ascii_case("Etag")
        && path_segments(&json_context.parent_path)
            .any(|segment| segment.eq_ignore_ascii_case("MediaSources"));

    is_user_data_item_id || is_media_source_etag
}

fn is_plugin_bootstrap(segments: &[String]) -> bool {
    matches!(segments, [plugin, endpoint]
        if plugin.eq_ignore_ascii_case("JellyfinEnhanced")
            && endpoint.eq_ignore_ascii_case("bootstrap"))
}

/// Jellyfin Enhanced's `/JellyfinEnhanced/bootstrap` lists its script groups
/// as `ComponentGroups: [{"id": "arr-links", "after": ["tags"], ...}]`. Those
/// ids are plugin module names, not media IDs. Virtualizing them mints a
/// permanent `media_mappings` row per name, and the client then rejects the
/// whole group list (its `after` references no longer match), falling back to
/// loading every component script at once. Jellyfin itself has no
/// `ComponentGroups` field, so matching the path segment is enough.
fn is_plugin_component_group_id(json_context: &JsonProcessingContext) -> bool {
    json_context.key.eq_ignore_ascii_case("id")
        && path_segments(&json_context.parent_path)
            .any(|segment| segment.eq_ignore_ascii_case("ComponentGroups"))
}

fn last_segment(path: &str) -> &str {
    path.rsplit('.')
        .next()
        .map(strip_array_index)
        .unwrap_or(path)
}

fn path_segments(path: &str) -> impl Iterator<Item = &str> {
    path.split('.').map(strip_array_index)
}

fn strip_array_index(segment: &str) -> &str {
    segment.split('[').next().unwrap_or(segment)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tag_cache_item_keys_are_remapped_but_item_list_fields_are_not() {
        let id = "744f282f643dbfe56d1307ff3bb0240e";
        // Jellyfin Enhanced tag cache: {"Items": {"<itemId>": {...}}}
        assert!(should_remap_map_key("Items"));
        assert!(is_remappable_map_key("Items", id));
        // Fields of an ordinary Items[0] entry report the same parent.
        for field in ["Name", "Type", "Genres", "ServerId", "Id"] {
            assert!(should_remap_map_key("Items[0]"));
            assert!(
                !is_remappable_map_key("Items[0]", field),
                "{field} must not be treated as a media ID"
            );
        }
        // Other map-key parents keep upstream behaviour.
        assert!(should_remap_map_key("Trickplay"));
        assert!(is_remappable_map_key("Trickplay", "not-an-id"));
        assert!(!should_remap_map_key("UserData"));
        assert!(!should_remap_map_key("ProviderIds"));
    }

    #[test]
    fn web_client_assets_are_not_rewritten() {
        for path in [
            "/web",
            "/web/",
            "/web/config.json",
            "/Web/themes/dark/theme.css",
        ] {
            assert_eq!(
                ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, path),
                ResponseProcessingProfile::Disabled,
                "{path}"
            );
        }
        // Segment match, not a bare prefix.
        for path in ["/webhooks/notify", "/Items/web"] {
            assert_ne!(
                ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, path),
                ResponseProcessingProfile::Disabled,
                "{path}"
            );
        }
    }

    #[test]
    fn playlist_queue_keys_are_not_media_ids() {
        for key in ["playlistItem0", "playlistItem1", "playlistItem12"] {
            assert!(!is_mappable_media_id("PlaylistItemId", key));
            assert!(!is_mappable_media_id("PlaylistItemIds", key));
        }
        assert!(is_mappable_media_id(
            "PlaylistItemId",
            "b1b9200a4a229b2986fffab3da94da62"
        ));
        // Other media-ID fields are issued by Jellyfin and stay unfiltered.
        assert!(is_mappable_media_id("Id", "movie"));
    }

    #[test]
    fn only_playlist_permission_reads_require_complete_json_processing() {
        for path in [
            "/Playlists/id",
            "/Playlists/id/Users",
            "/Playlists/id/Users/user/",
            "/%50laylists/id/%55sers",
        ] {
            let profile = ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, path);
            assert_eq!(profile, ResponseProcessingProfile::PlaylistPermissions);
            assert!(profile.requires_json());
        }
        for (method, path) in [
            (hyper::Method::POST, "/Playlists/id"),
            (hyper::Method::GET, "/Playlists/id/Items"),
            (hyper::Method::GET, "/Playlists/id/InstantMix"),
            (hyper::Method::GET, "/Collections/id"),
        ] {
            let profile = ResponseProcessingProfile::for_proxy_request(&method, path);
            assert_eq!(profile, ResponseProcessingProfile::BestEffortMedia);
            assert!(!profile.requires_json());
        }
    }

    #[test]
    fn plugin_routes_only_mint_id_shaped_values() {
        for (method, path) in [
            (hyper::Method::GET, "/JellyfinEnhanced/public-config"),
            (hyper::Method::GET, "/jellyfinenhanced/tag-presets"),
            (hyper::Method::GET, "/JellyfinEnhanced/bootstrap/extra"),
            (hyper::Method::POST, "/JellyfinEnhanced/bootstrap"),
            (hyper::Method::GET, "/TranscodeDownloader/ClientScript"),
        ] {
            let profile = ResponseProcessingProfile::for_proxy_request(&method, path);
            assert_eq!(
                profile,
                ResponseProcessingProfile::PluginMedia,
                "{method} {path}"
            );
            assert!(profile.requires_id_shape());
        }
        assert!(ResponseProcessingProfile::PluginBootstrap.requires_id_shape());
        for path in ["/Items", "/Users/u/Items/Latest", "/Sessions/Playing"] {
            let profile = ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, path);
            assert_eq!(
                profile,
                ResponseProcessingProfile::BestEffortMedia,
                "{path}"
            );
            assert!(!profile.requires_id_shape());
        }
    }

    #[test]
    fn only_enhanced_bootstrap_reads_use_the_bootstrap_profile() {
        for path in [
            "/JellyfinEnhanced/bootstrap",
            "/jellyfinenhanced/Bootstrap/",
        ] {
            let profile = ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, path);
            assert_eq!(
                profile,
                ResponseProcessingProfile::PluginBootstrap,
                "{path}"
            );
            assert!(!profile.requires_json());
        }
        assert_eq!(
            ResponseProcessingProfile::for_proxy_request(&hyper::Method::GET, "/Other/bootstrap"),
            ResponseProcessingProfile::BestEffortMedia
        );
    }
}
