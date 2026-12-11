//! Jellyfin route/query identity conventions shared by routing and translation.
pub(crate) static MEDIA_ID_PATH_TAGS: &[&str] = &[
    "Items",
    "Items/RemoteSearch/Apply",
    "Audio",
    "Shows",
    "Videos",
    "Playlists",
    "Collections",
    "PlayedItems",
    "FavoriteItems",
    "MediaSegments",
    "PlayingItems",
    "Recordings",
    "Channels",
    "Programs",
    "SeriesTimers",
    "Timers",
    "UserFavoriteItems",
    "UserItems",
    "UserPlayedItems",
];

// Image Tag values are opaque cache tokens, not media identities.
pub(crate) static MEDIA_ID_QUERY_TAGS: &[&str] = &[
    "AlbumId",
    "AlbumIds",
    "ParentId",
    "ItemId",
    "SeriesId",
    "LibrarySeriesId",
    "ChannelIds",
    "ProgramId",
    "GenreIds",
    "StudioIds",
    "ExcludeItemIds",
    "SeriesTimerId",
    "MediaSourceId",
    "SeasonId",
    "startItemId",
    "IDs",
    "EntryIds",
    "PlaylistItemId",
    "PlaylistItemIds",
    "PersonIds",
    "ArtistIds",
    "ContributingArtistIds",
    "AlbumArtistIds",
    "ExcludeArtistIds",
];
pub(crate) static API_KEY_QUERY_TAGS: &[&str] = &["api_key", "ApiKey"];
pub(crate) static USER_ID_PATH_TAGS: &[&str] = &[
    "Users",
    "Jellyfin.Plugin.KodiSyncQueue",
    // Jellyfin Enhanced (github.com/n00bcodr/Jellyfin-Enhanced) puts the user
    // ID in the path on its own routes, e.g.
    // `/JellyfinEnhanced/user-settings/{userId}/settings.json`. Without these
    // tags the virtual user ID reaches the backend unmapped and the plugin
    // answers 403, so per-user settings, shortcuts, bookmarks, hidden content
    // and the tag cache silently fail to load or save.
    "user-settings",
    "hidden-content",
    "tag-cache",
    "tag-data",
    "watch-progress",
    "file-size",
];

/// Routes that address a resource by user ID *and* media ID, as
/// `/JellyfinEnhanced/{tag}/{userId}/{itemId}`. The media ID is two segments
/// after the tag rather than one, so it needs an explicit offset: the segment
/// in front of it is the user ID, not a literal that can be matched.
pub(crate) static MEDIA_ID_PATH_TAGS_WITH_OFFSET: &[(&str, usize)] =
    &[("watch-progress", 2), ("file-size", 2)];

/// Every path tag that can locate a media ID, with the offset of the ID after
/// the tag (see [`crate::protocol::url::contains_id_at_offset`]).
pub(crate) fn media_id_path_tags() -> impl Iterator<Item = (&'static str, usize)> {
    MEDIA_ID_PATH_TAGS
        .iter()
        .map(|&tag| (tag, 1))
        .chain(MEDIA_ID_PATH_TAGS_WITH_OFFSET.iter().copied())
}
pub(crate) static USER_ID_QUERY_TAGS: &[&str] = &["UserId"];

pub(crate) fn matches_case_insensitive(value: &str, candidates: &[&str]) -> bool {
    candidates
        .iter()
        .any(|candidate| value.eq_ignore_ascii_case(candidate))
}

/// Playback-report route kinds that change proxy playback-session bindings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PlaybackSessionAction {
    Start,
    Refresh,
    Remove,
}

/// Recognize playback reports after the caller has stripped its proxy prefix.
pub(crate) fn playback_session_action(
    method: &hyper::Method,
    request_path: &str,
) -> Option<PlaybackSessionAction> {
    if method != hyper::Method::POST {
        return None;
    }

    let path = request_path.trim_end_matches('/');
    if path.eq_ignore_ascii_case("/Sessions/Playing") {
        Some(PlaybackSessionAction::Start)
    } else if path.eq_ignore_ascii_case("/Sessions/Playing/Progress") {
        Some(PlaybackSessionAction::Refresh)
    } else if path.eq_ignore_ascii_case("/Sessions/Playing/Stopped") {
        Some(PlaybackSessionAction::Remove)
    } else {
        None
    }
}

#[cfg(test)]
mod jellyfin_enhanced_route_tests {
    use super::{media_id_path_tags, USER_ID_PATH_TAGS};
    use crate::protocol::url::{contains_id, contains_id_at_offset};

    const USER: &str = "8502fd20-3583-4ea0-b058-ed4b4fc78e7b";
    const ITEM: &str = "0ac31223-37b9-4e40-bf48-79c473d07aca";

    fn url(path: &str) -> url::Url {
        url::Url::parse(&format!("https://example.com{path}")).unwrap()
    }

    /// Each Jellyfin Enhanced per-user route must resolve its user ID through
    /// some tag in USER_ID_PATH_TAGS, otherwise the virtual ID reaches the
    /// backend and it answers 403.
    #[test]
    fn jellyfin_enhanced_user_routes_resolve_a_user_id() {
        for path in [
            format!("/JellyfinEnhanced/user-settings/{USER}/settings.json"),
            format!("/JellyfinEnhanced/user-settings/{USER}/shortcuts.json"),
            format!("/JellyfinEnhanced/user-settings/{USER}/bookmark.json"),
            format!("/JellyfinEnhanced/user-settings/{USER}/elsewhere.json"),
            format!("/JellyfinEnhanced/user-settings/{USER}/hidden-content.json"),
            format!("/JellyfinEnhanced/tag-cache/{USER}"),
            format!("/JellyfinEnhanced/tag-data/{USER}"),
            format!("/JellyfinEnhanced/watch-progress/{USER}/{ITEM}"),
            format!("/JellyfinEnhanced/file-size/{USER}/{ITEM}"),
            format!("/JellyfinEnhanced/admin/hidden-content/{USER}"),
        ] {
            let found = USER_ID_PATH_TAGS
                .iter()
                .find_map(|tag| contains_id(&url(&path), tag));
            assert_eq!(found.as_deref(), Some(USER), "{path}");
        }
    }

    #[test]
    fn jellyfin_enhanced_item_routes_resolve_the_media_id_not_the_user_id() {
        for path in [
            format!("/JellyfinEnhanced/watch-progress/{USER}/{ITEM}"),
            format!("/JellyfinEnhanced/file-size/{USER}/{ITEM}"),
        ] {
            let found: Vec<_> = media_id_path_tags()
                .filter_map(|(tag, offset)| contains_id_at_offset(&url(&path), tag, offset))
                .collect();
            assert_eq!(found, vec![ITEM.to_string()], "{path}");
        }
    }

    #[test]
    fn ordinary_routes_are_unchanged() {
        let found: Vec<_> = media_id_path_tags()
            .filter_map(|(tag, offset)| {
                contains_id_at_offset(&url(&format!("/Items/{ITEM}/Images")), tag, offset)
            })
            .collect();
        assert_eq!(found, vec![ITEM.to_string()]);
    }
}
