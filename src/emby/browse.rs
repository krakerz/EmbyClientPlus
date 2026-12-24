use std::sync::atomic::{AtomicU32, Ordering};

use anyhow::Result;

use super::EmbyClient;
use super::models::{BaseItem, QueryResult, Recommendation};

/// Extra fields every browse request asks for, on top of Emby's defaults.
pub(super) const FIELDS: &str = "Overview,ProductionYear,PremiereDate,DateCreated,OfficialRating,CommunityRating,PrimaryImageAspectRatio,Genres";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImageKind {
    Primary,
    Backdrop,
    Thumb,
}

impl ImageKind {
    fn path_segment(self) -> &'static str {
        match self {
            ImageKind::Primary => "Primary",
            ImageKind::Backdrop => "Backdrop",
            ImageKind::Thumb => "Thumb",
        }
    }
}

/// An image to fetch: which item owns it, and the tag that versions it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImageRef {
    pub item_id: String,
    pub kind: ImageKind,
    pub tag: String,
}

/// Parameters for the generic `/Users/{id}/Items` listing, shared by the
/// library grid and search.
#[derive(Debug, Clone, Default)]
pub struct ItemQuery {
    pub parent_id: Option<String>,
    pub include_types: Option<&'static str>,
    pub search_term: Option<String>,
    pub recursive: bool,
    /// Emby `SortBy` value. Unset means `SortName`, except for searches,
    /// which then keep Emby's relevance order.
    pub sort_by: Option<&'static str>,
    pub descending: bool,
    /// Emby `Filters` values, e.g. `IsUnplayed`, `IsFavorite`.
    pub filters: Vec<&'static str>,
    pub genre_id: Option<String>,
    pub tag_id: Option<String>,
    pub person_id: Option<String>,
    /// Only items that have these images, e.g. "Primary".
    pub image_types: Option<&'static str>,
    pub artist_id: Option<String>,
    /// Only lists (collections, playlists) holding this item.
    pub list_item_id: Option<String>,
    /// More `Fields` on top of [`FIELDS`].
    pub extra_fields: Option<&'static str>,
    /// Only these items (comma-separated ids).
    pub ids: Option<String>,
    /// Only these production years (comma-separated).
    pub years: Option<String>,
    /// Only HD (`true`) or SD (`false`) items. Series have no streams of
    /// their own, so this only means something for movies and episodes.
    pub is_hd: Option<bool>,
    /// Only items with (`true`) / without subtitles; same caveat as `is_hd`.
    pub has_subtitles: Option<bool>,
    /// Only these ratings (`|`-separated, Emby's own delimiter).
    pub official_ratings: Option<String>,
    pub start: usize,
    pub limit: usize,
}

impl ItemQuery {
    fn to_query_string(&self) -> String {
        let fields = match self.extra_fields {
            Some(extra) => format!("{FIELDS},{extra}"),
            None => FIELDS.to_string(),
        };
        let mut params = vec![("Fields", fields)];
        let sort_by = match (self.sort_by, &self.search_term) {
            (Some(sort_by), _) => Some(sort_by),
            (None, Some(_)) => None,
            (None, None) => Some("SortName"),
        };
        if let Some(sort_by) = sort_by {
            params.push(("SortBy", sort_by.to_string()));
            let order = if self.descending {
                "Descending"
            } else {
                "Ascending"
            };
            params.push(("SortOrder", order.to_string()));
        }
        params.extend([
            ("StartIndex", self.start.to_string()),
            ("Limit", self.limit.to_string()),
            ("Recursive", self.recursive.to_string()),
            ("EnableTotalRecordCount", "true".to_string()),
        ]);
        if let Some(parent_id) = &self.parent_id {
            params.push(("ParentId", parent_id.clone()));
        }
        if let Some(types) = self.include_types {
            params.push(("IncludeItemTypes", types.to_string()));
        }
        if let Some(term) = &self.search_term {
            params.push(("SearchTerm", term.clone()));
        }
        if !self.filters.is_empty() {
            params.push(("Filters", self.filters.join(",")));
        }
        if let Some(genre_id) = &self.genre_id {
            params.push(("GenreIds", genre_id.clone()));
        }
        if let Some(tag_id) = &self.tag_id {
            params.push(("TagIds", tag_id.clone()));
        }
        if let Some(person_id) = &self.person_id {
            params.push(("PersonIds", person_id.clone()));
        }
        if let Some(artist_id) = &self.artist_id {
            params.push(("ArtistIds", artist_id.clone()));
        }
        if let Some(list_item_id) = &self.list_item_id {
            params.push(("ListItemIds", list_item_id.clone()));
        }
        if let Some(image_types) = self.image_types {
            params.push(("ImageTypes", image_types.to_string()));
        }
        if let Some(ids) = &self.ids {
            params.push(("Ids", ids.clone()));
        }
        if let Some(years) = &self.years {
            params.push(("Years", years.clone()));
        }
        if let Some(is_hd) = self.is_hd {
            params.push(("IsHD", is_hd.to_string()));
        }
        if let Some(has_subtitles) = self.has_subtitles {
            params.push(("HasSubtitles", has_subtitles.to_string()));
        }
        if let Some(ratings) = &self.official_ratings {
            params.push(("OfficialRatings", ratings.clone()));
        }
        params
            .iter()
            .map(|(key, value)| format!("{key}={}", encode(value)))
            .collect::<Vec<_>>()
            .join("&")
    }
}

impl EmbyClient {
    /// The series under `parent_id` you've started and not finished: an
    /// episode watched or part-watched, some left. Emby has no filter for that on series themselves
    /// (they're never "resumable"), so it's worked out from the episodes.
    pub async fn started_series_ids(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
    ) -> Result<Vec<String>> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Episode {
            series_id: Option<String>,
        }
        let parent = parent_id.map_or(String::new(), |id| format!("&ParentId={id}"));
        let mut ids: Vec<String> = Vec::new();
        for filter in ["IsPlayed", "IsResumable"] {
            let page: QueryResult<Episode> = self
                .get(&format!(
                    "/emby/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Episode\
                     &Filters={filter}&Fields=SeriesId&EnableImages=false\
                     &EnableUserData=false{parent}"
                ))
                .await?;
            for id in page.items.into_iter().filter_map(|e| e.series_id) {
                if !ids.contains(&id) {
                    ids.push(id);
                }
            }
        }
        // Only the unfinished ones, asked in batches: a long watch history
        // would make one address too long for the server.
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Series {
            id: String,
        }
        let mut unfinished = Vec::new();
        for batch in ids.chunks(100) {
            let page: QueryResult<Series> = self
                .get(&format!(
                    "/emby/Users/{user_id}/Items?IncludeItemTypes=Series&Filters=IsUnplayed\
                     &EnableImages=false&EnableUserData=false&Ids={}",
                    batch.join(",")
                ))
                .await?;
            unfinished.extend(page.items.into_iter().map(|s| s.id));
        }
        Ok(unfinished)
    }

    /// Ids of the movies (or, for `series`, the series with an episode)
    /// added since `cutoff` (`YYYY-MM-DDTHH:MM:SS`, UTC). Emby has no
    /// "added since" filter, so this walks the items newest-added first
    /// and stops at the first one older than that.
    pub async fn added_since_ids(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
        series: bool,
        cutoff: &str,
    ) -> Result<Vec<String>> {
        #[derive(serde::Deserialize, Default)]
        #[serde(rename_all = "PascalCase", default)]
        struct Added {
            id: String,
            series_id: Option<String>,
            date_created: Option<String>,
        }
        const PAGE: usize = 500;
        let item_type = if series { "Episode" } else { "Movie" };
        let parent = parent_id.map_or(String::new(), |id| format!("&ParentId={id}"));
        let mut ids: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut start = 0;
        loop {
            let page: QueryResult<Added> = self
                .get(&format!(
                    "/emby/Users/{user_id}/Items?Recursive=true&IncludeItemTypes={item_type}\
                     &SortBy=DateCreated&SortOrder=Descending&Fields=DateCreated,SeriesId\
                     &EnableImages=false&EnableUserData=false&EnableTotalRecordCount=false\
                     &StartIndex={start}&Limit={PAGE}{parent}"
                ))
                .await?;
            let received = page.items.len();
            for item in page.items {
                // ISO 8601 in UTC sorts as text; a missing date sorts last.
                if item.date_created.as_deref().is_none_or(|d| d < cutoff) {
                    return Ok(ids);
                }
                let id = if series {
                    item.series_id
                } else {
                    Some(item.id)
                };
                if let Some(id) = id.filter(|id| seen.insert(id.clone())) {
                    ids.push(id);
                }
            }
            if received < PAGE {
                return Ok(ids);
            }
            start += received;
        }
    }

    /// Ids of the series with an episode matching `is_hd` / `has_subtitles`:
    /// those filters don't apply to a series itself.
    pub async fn series_ids_with_episodes(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
        is_hd: Option<bool>,
        has_subtitles: Option<bool>,
    ) -> Result<Vec<String>> {
        #[derive(serde::Deserialize)]
        #[serde(rename_all = "PascalCase")]
        struct Episode {
            series_id: Option<String>,
        }
        const PAGE: usize = 1000;
        let mut filters = String::new();
        if let Some(is_hd) = is_hd {
            filters.push_str(&format!("&IsHD={is_hd}"));
        }
        if let Some(has_subtitles) = has_subtitles {
            filters.push_str(&format!("&HasSubtitles={has_subtitles}"));
        }
        let parent = parent_id.map_or(String::new(), |id| format!("&ParentId={id}"));
        let mut ids: Vec<String> = Vec::new();
        let mut seen = std::collections::HashSet::new();
        let mut start = 0;
        loop {
            let page: QueryResult<Episode> = self
                .get(&format!(
                    "/emby/Users/{user_id}/Items?Recursive=true&IncludeItemTypes=Episode\
                     &Fields=SeriesId&EnableImages=false&EnableUserData=false\
                     &EnableTotalRecordCount=false&StartIndex={start}&Limit={PAGE}\
                     {filters}{parent}"
                ))
                .await?;
            let received = page.items.len();
            for id in page.items.into_iter().filter_map(|e| e.series_id) {
                if seen.insert(id.clone()) {
                    ids.push(id);
                }
            }
            if received < PAGE {
                return Ok(ids);
            }
            start += received;
        }
    }

    /// The official ratings (PG-13, TV-MA, ...) among `item_type` items
    /// under `parent_id`.
    pub async fn official_ratings(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
        item_type: &str,
    ) -> Result<Vec<String>> {
        let parent = parent_id.map_or(String::new(), |id| format!("&ParentId={id}"));
        let value: serde_json::Value = self
            .get(&format!(
                "/emby/OfficialRatings?UserId={user_id}&IncludeItemTypes={item_type}\
                 &Recursive=true{parent}"
            ))
            .await?;
        Ok(parse_official_ratings(&value))
    }

    /// The user's top-level libraries.
    pub async fn views(&self, user_id: &str) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> =
            self.get(&format!("/emby/Users/{user_id}/Views")).await?;
        Ok(result.items)
    }

    /// Every library the user can see, including ones hidden from Home
    /// (which `views` leaves out).
    pub async fn media_folders(&self) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self.get("/emby/Library/MediaFolders").await?;
        Ok(result.items)
    }

    /// The user's library order and hidden libraries.
    pub async fn view_settings(&self, user_id: &str) -> Result<crate::emby::models::ViewSettings> {
        let user: crate::emby::models::UserWithSettings =
            self.get(&format!("/emby/Users/{user_id}")).await?;
        Ok(user.configuration)
    }

    /// Partially watched videos, most recent first, optionally within one
    /// library.
    pub async fn resume(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Users/{user_id}/Items/Resume?Limit={limit}&MediaTypes=Video&Recursive=true&Fields={FIELDS}{}",
                parent_param(parent_id)
            ))
            .await?;
        Ok(result.items)
    }

    /// The next unwatched episode of each series in progress, optionally
    /// within one library.
    pub async fn next_up(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Shows/NextUp?UserId={user_id}&Limit={limit}&Fields={FIELDS}{}",
                parent_param(parent_id)
            ))
            .await?;
        Ok(result.items)
    }

    /// Episodes that haven't aired yet, soonest first.
    pub async fn upcoming(
        &self,
        user_id: &str,
        parent_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Shows/Upcoming?UserId={user_id}&Limit={limit}&Fields={FIELDS}&EnableTotalRecordCount=false{}",
                parent_param(parent_id)
            ))
            .await?;
        Ok(result.items)
    }

    /// Genres used in a library.
    pub async fn genres(
        &self,
        user_id: &str,
        parent_id: &str,
        include_types: &str,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Genres?UserId={user_id}&ParentId={parent_id}&IncludeItemTypes={include_types}&Recursive=true&SortBy=SortName"
            ))
            .await?;
        Ok(result.items)
    }

    /// Tags used in a library.
    pub async fn tags(
        &self,
        user_id: &str,
        parent_id: &str,
        include_types: &str,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Tags?UserId={user_id}&ParentId={parent_id}&IncludeItemTypes={include_types}&Recursive=true&SortBy=SortName"
            ))
            .await?;
        Ok(result.items)
    }

    /// "Because you watched X"-style rows for a movie library.
    pub async fn movie_recommendations(
        &self,
        user_id: &str,
        parent_id: &str,
        categories: usize,
        items_per_category: usize,
    ) -> Result<Vec<Recommendation>> {
        self.get(&format!(
            "/emby/Movies/Recommendations?UserId={user_id}&ParentId={parent_id}&CategoryLimit={categories}&ItemLimit={items_per_category}&Fields={FIELDS}"
        ))
        .await
    }

    /// Recently added items in one library; episodes are grouped under
    /// their series, as Emby's own home screen does.
    pub async fn latest(
        &self,
        user_id: &str,
        parent_id: &str,
        limit: usize,
    ) -> Result<Vec<BaseItem>> {
        // This endpoint returns a bare array rather than a QueryResult.
        self.get(&format!(
            "/emby/Users/{user_id}/Items/Latest?ParentId={parent_id}&Limit={limit}&GroupItems=true&Fields={FIELDS}"
        ))
        .await
    }

    pub async fn items(&self, user_id: &str, query: &ItemQuery) -> Result<QueryResult<BaseItem>> {
        self.get(&format!(
            "/emby/Users/{user_id}/Items?{}",
            query.to_query_string()
        ))
        .await
    }

    /// Id and name of every item of `types` (comma-separated), for matching
    /// titles client-side. Small enough to fetch unpaged.
    pub async fn item_names(&self, user_id: &str, types: &str) -> Result<Vec<ItemName>> {
        let result: QueryResult<ItemName> = self.get(&item_names_path(user_id, types)).await?;
        Ok(result.items)
    }

    /// What was played, newest first: watched and partly watched movies and
    /// episodes (Emby can't ask for both at once), up to `limit`.
    pub async fn history(&self, user_id: &str, limit: usize) -> Result<Vec<BaseItem>> {
        let mut played = Vec::new();
        for filter in ["IsPlayed", "IsResumable"] {
            let query = ItemQuery {
                include_types: Some("Movie,Episode"),
                recursive: true,
                sort_by: Some("DatePlayed"),
                descending: true,
                filters: vec![filter],
                // Not in Emby's documented list, but what its own client
                // asks for to get `UserData.LastPlayedDate`.
                extra_fields: Some("UserDataLastPlayedDate"),
                limit,
                ..Default::default()
            };
            played.extend(self.items(user_id, &query).await?.items);
        }
        Ok(newest_played(played, limit))
    }

    pub async fn seasons(&self, series_id: &str, user_id: &str) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Shows/{series_id}/Seasons?UserId={user_id}&Fields={FIELDS},EndDate,ProviderIds"
            ))
            .await?;
        Ok(result.items)
    }

    pub async fn episodes(
        &self,
        series_id: &str,
        season_id: &str,
        user_id: &str,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Shows/{series_id}/Episodes?SeasonId={season_id}&UserId={user_id}&Fields={FIELDS},ProviderIds"
            ))
            .await?;
        Ok(result.items)
    }

    /// One item with its cast (`People`).
    pub async fn item(&self, user_id: &str, item_id: &str) -> Result<BaseItem> {
        self.get(&format!(
            "/emby/Users/{user_id}/Items/{item_id}?Fields={FIELDS},People,RemoteTrailers,LocalTrailerCount,MediaStreams,OriginalTitle,Studios,Tags,Taglines,ProductionLocations,EndDate,Status,CriticRating,ProviderIds"
        ))
        .await
    }

    /// A music library's album artists.
    pub async fn album_artists(&self, user_id: &str, parent_id: &str) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Artists/AlbumArtists?UserId={user_id}&ParentId={parent_id}&SortBy=SortName&Fields={FIELDS}"
            ))
            .await?;
        Ok(result.items)
    }

    /// An album's tracks in disc/track order.
    pub async fn album_tracks(&self, user_id: &str, album_id: &str) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Users/{user_id}/Items?ParentId={album_id}&IncludeItemTypes=Audio&Recursive=true&SortBy=ParentIndexNumber,IndexNumber,SortName&Fields={FIELDS}"
            ))
            .await?;
        Ok(result.items)
    }

    /// Trailer files stored alongside a movie.
    pub async fn local_trailers(&self, user_id: &str, item_id: &str) -> Result<Vec<BaseItem>> {
        self.get(&format!(
            "/emby/Users/{user_id}/Items/{item_id}/LocalTrailers"
        ))
        .await
    }

    /// The id of the library (collection folder) an item lives in.
    pub async fn library_of(&self, user_id: &str, item_id: &str) -> Result<Option<String>> {
        let ancestors: Vec<BaseItem> = self
            .get(&format!("/emby/Items/{item_id}/Ancestors?UserId={user_id}"))
            .await?;
        Ok(ancestors
            .into_iter()
            .find(|item| item.item_type == "CollectionFolder")
            .map(|item| item.id))
    }

    /// Extras (featurettes, behind the scenes, ...) of a movie or series.
    pub async fn special_features(&self, user_id: &str, item_id: &str) -> Result<Vec<BaseItem>> {
        self.get(&format!(
            "/emby/Users/{user_id}/Items/{item_id}/SpecialFeatures"
        ))
        .await
    }

    /// The other parts of a multi-part movie.
    pub async fn additional_parts(&self, user_id: &str, item_id: &str) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Videos/{item_id}/AdditionalParts?UserId={user_id}"
            ))
            .await?;
        Ok(result.items)
    }

    /// People (cast and crew) whose name matches `term`.
    pub async fn search_people(
        &self,
        user_id: &str,
        term: &str,
        limit: usize,
    ) -> Result<QueryResult<BaseItem>> {
        self.get(&format!(
            "/emby/Persons?UserId={user_id}&SearchTerm={}&Limit={limit}&EnableTotalRecordCount=true&Fields={FIELDS}",
            encode(term)
        ))
        .await
    }

    /// Movie and show genres or tags (`endpoint` is "Genres" or "Tags")
    /// whose name matches `term`.
    pub async fn search_categories(
        &self,
        endpoint: &str,
        user_id: &str,
        term: &str,
        limit: usize,
    ) -> Result<QueryResult<BaseItem>> {
        self.get(&format!(
            "/emby/{endpoint}?UserId={user_id}&SearchTerm={}&IncludeItemTypes=Movie,Series&Recursive=true&Limit={limit}&EnableTotalRecordCount=true&Fields={FIELDS}",
            encode(term)
        ))
        .await
    }

    /// Music artists whose name matches `term`.
    pub async fn search_artists(
        &self,
        user_id: &str,
        term: &str,
        limit: usize,
    ) -> Result<QueryResult<BaseItem>> {
        self.get(&format!(
            "/emby/Artists?UserId={user_id}&SearchTerm={}&Limit={limit}&EnableTotalRecordCount=true&Fields={FIELDS}",
            encode(term)
        ))
        .await
    }

    /// Titles Emby considers similar to `item_id`.
    pub async fn similar(
        &self,
        user_id: &str,
        item_id: &str,
        limit: usize,
    ) -> Result<Vec<BaseItem>> {
        let result: QueryResult<BaseItem> = self
            .get(&format!(
                "/emby/Items/{item_id}/Similar?UserId={user_id}&Limit={limit}&Fields={FIELDS}"
            ))
            .await?;
        Ok(result.items)
    }

    /// Marks an item (or every episode of a series/season) watched or not.
    pub async fn set_played(&self, user_id: &str, item_id: &str, played: bool) -> Result<()> {
        let path = format!("/emby/Users/{user_id}/PlayedItems/{item_id}");
        if played {
            self.post_empty(&path, &serde_json::json!({})).await
        } else {
            self.delete(&path).await
        }
    }

    pub async fn set_favorite(&self, user_id: &str, item_id: &str, favorite: bool) -> Result<()> {
        let path = format!("/emby/Users/{user_id}/FavoriteItems/{item_id}");
        if favorite {
            self.post_empty(&path, &serde_json::json!({})).await
        } else {
            self.delete(&path).await
        }
    }

    /// Server-relative image path, resized server-side to `max_width`, at
    /// the user's artwork quality. Emby keeps its resized copies, so it
    /// encodes each size/quality once.
    pub fn image_path(image: &ImageRef, max_width: u32) -> String {
        image_path_at(image, max_width, IMAGE_QUALITY.load(Ordering::Relaxed))
    }
}

/// JPEG quality Emby encodes artwork at; lower it to download less.
pub const DEFAULT_IMAGE_QUALITY: u32 = 90;

static IMAGE_QUALITY: AtomicU32 = AtomicU32::new(DEFAULT_IMAGE_QUALITY);

/// Sets the artwork quality (1–100, or 0 for the server's own default) for
/// every image requested from now on.
pub fn set_image_quality(quality: u32) {
    IMAGE_QUALITY.store(quality.min(100), Ordering::Relaxed);
}

fn image_path_at(image: &ImageRef, max_width: u32, quality: u32) -> String {
    let mut path = format!(
        "/emby/Items/{}/Images/{}?maxWidth={max_width}&tag={}",
        image.item_id,
        image.kind.path_segment(),
        encode(&image.tag)
    );
    // 0: no parameter, so the server picks its own quality.
    if quality > 0 {
        path.push_str(&format!("&quality={quality}"));
    }
    path
}

impl BaseItem {
    /// Portrait poster. Episodes' own Primary is a 16:9 still, so they use
    /// the series poster first; everything else uses its own.
    pub fn poster(&self) -> Option<ImageRef> {
        let own = self
            .image_tags
            .get("Primary")
            .map(|tag| image(&self.id, ImageKind::Primary, tag));
        let series = match (&self.series_id, &self.series_primary_image_tag) {
            (Some(series_id), Some(tag)) => Some(image(series_id, ImageKind::Primary, tag)),
            _ => None,
        };
        if self.item_type == "Episode" {
            return series.or(own);
        }
        // Tracks usually carry their album's cover rather than their own.
        let album = match (&self.album_id, &self.album_primary_image_tag) {
            (Some(album_id), Some(tag)) => Some(image(album_id, ImageKind::Primary, tag)),
            _ => None,
        };
        // What Emby itself falls back to (Emby web shows the same).
        let borrowed = match (&self.primary_image_item_id, &self.primary_image_tag) {
            (Some(item_id), Some(tag)) => Some(image(item_id, ImageKind::Primary, tag)),
            _ => None,
        };
        own.or(series).or(album).or(borrowed)
    }

    /// Wide fan art: the item's own, else its parent's (episodes/seasons).
    pub fn backdrop(&self) -> Option<ImageRef> {
        if let Some(tag) = self.backdrop_image_tags.first() {
            return Some(image(&self.id, ImageKind::Backdrop, tag));
        }
        match (
            &self.parent_backdrop_item_id,
            self.parent_backdrop_image_tags.first(),
        ) {
            (Some(parent_id), Some(tag)) => Some(image(parent_id, ImageKind::Backdrop, tag)),
            _ => None,
        }
    }

    /// 16:9 series art for an episode (no spoilers): the series thumb,
    /// then its backdrop, then the episode's own landscape art.
    pub fn series_landscape(&self) -> Option<ImageRef> {
        if let (Some(parent_id), Some(tag)) =
            (&self.parent_thumb_item_id, &self.parent_thumb_image_tag)
        {
            return Some(image(parent_id, ImageKind::Thumb, tag));
        }
        if let (Some(parent_id), Some(tag)) = (
            &self.parent_backdrop_item_id,
            self.parent_backdrop_image_tags.first(),
        ) {
            return Some(image(parent_id, ImageKind::Backdrop, tag));
        }
        self.landscape()
    }

    /// 16:9 card art. Episodes use their own still (their Primary image),
    /// and libraries their tile art (Primary, as Emby's apps show it: a
    /// Trailers channel's Thumb is a different picture); everything else
    /// prefers a Thumb, then falls back to a backdrop.
    pub fn landscape(&self) -> Option<ImageRef> {
        let primary_first = matches!(
            self.item_type.as_str(),
            "Episode" | "CollectionFolder" | "UserView" | "Channel"
        );
        if primary_first && let Some(tag) = self.image_tags.get("Primary") {
            return Some(image(&self.id, ImageKind::Primary, tag));
        }
        if let Some(tag) = self.image_tags.get("Thumb") {
            return Some(image(&self.id, ImageKind::Thumb, tag));
        }
        if let (Some(parent_id), Some(tag)) =
            (&self.parent_thumb_item_id, &self.parent_thumb_image_tag)
        {
            return Some(image(parent_id, ImageKind::Thumb, tag));
        }
        self.backdrop()
    }

    /// Where to resume. Watched items count too: rewatching one keeps it
    /// watched while Emby stores the new position (finishing resets it).
    pub fn resume_ticks(&self) -> i64 {
        self.user_data
            .as_ref()
            .map_or(0, |data| data.playback_position_ticks)
    }

    /// Watched fraction (0..=1) for progress bars, if partially watched.
    pub fn progress(&self) -> Option<f64> {
        let ticks = self.resume_ticks();
        let runtime = self.run_time_ticks?;
        (ticks > 0 && runtime > 0).then(|| (ticks as f64 / runtime as f64).clamp(0.0, 1.0))
    }

    pub fn played(&self) -> bool {
        self.user_data.as_ref().is_some_and(|data| data.played)
    }

    /// Episodes not yet watched (series, seasons); 0 when unknown.
    pub fn unplayed_count(&self) -> i32 {
        self.user_data
            .as_ref()
            .and_then(|data| data.unplayed_item_count)
            .unwrap_or(0)
    }

    pub fn is_favorite(&self) -> bool {
        self.user_data.as_ref().is_some_and(|data| data.is_favorite)
    }

    /// Containers whose cover may have to come from their contents.
    pub fn is_folder(&self) -> bool {
        matches!(
            self.item_type.as_str(),
            "Folder" | "CollectionFolder" | "BoxSet" | "UserView"
        )
    }

    /// Libraries and channels (Home's "My Media" tiles, the Trailers
    /// channel): can't be marked watched or favourited, so they get no menu.
    pub fn is_library(&self) -> bool {
        matches!(
            self.item_type.as_str(),
            "CollectionFolder" | "UserView" | "Channel"
        )
    }

    pub fn is_playable(&self) -> bool {
        matches!(
            self.item_type.as_str(),
            "Movie" | "Episode" | "Video" | "MusicVideo" | "Trailer" | "Audio"
        )
    }

    pub fn is_audio(&self) -> bool {
        self.item_type == "Audio"
    }

    /// The first album artist, for album/track subtitles and links.
    pub fn artist(&self) -> Option<&str> {
        self.album_artist
            .as_deref()
            .or_else(|| self.album_artists.first().map(|a| a.name.as_str()))
            .or_else(|| self.artist_items.first().map(|a| a.name.as_str()))
    }

    /// "S1:E4 · Name" for episodes, the plain name otherwise.
    pub fn episode_label(&self) -> String {
        match (self.parent_index_number, self.index_number) {
            (Some(season), Some(episode)) if self.item_type == "Episode" => {
                format!("S{season}:E{episode} · {}", self.name)
            }
            (None, Some(episode)) if self.item_type == "Episode" => {
                format!("E{episode} · {}", self.name)
            }
            _ => self.name.clone(),
        }
    }
}

fn parent_param(parent_id: Option<&str>) -> String {
    parent_id.map_or_else(String::new, |id| format!("&ParentId={}", encode(id)))
}

fn image(item_id: &str, kind: ImageKind, tag: &str) -> ImageRef {
    ImageRef {
        item_id: item_id.to_string(),
        kind,
        tag: tag.to_string(),
    }
}

/// Just an item's id and title.
#[derive(Debug, Clone, serde::Deserialize)]
pub struct ItemName {
    #[serde(rename = "Id")]
    pub id: String,
    #[serde(rename = "Name", default)]
    pub name: String,
}

fn item_names_path(user_id: &str, types: &str) -> String {
    format!(
        "/emby/Users/{user_id}/Items?Recursive=true&IncludeItemTypes={}&EnableImages=false&EnableUserData=false&Fields=",
        encode(types)
    )
}

/// Percent-encodes a query value (RFC 3986 unreserved characters pass).
pub(super) fn encode(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' | b',' => {
                out.push(byte as char)
            }
            _ => out.push_str(&format!("%{byte:02X}")),
        }
    }
    out
}

/// The ratings in an `/OfficialRatings` reply: `{"Items":[{"Name":"PG"}]}`
/// (bare names are accepted too). Anything else is no ratings.
fn parse_official_ratings(value: &serde_json::Value) -> Vec<String> {
    let items = value.get("Items").unwrap_or(value);
    let mut ratings: Vec<String> = items
        .as_array()
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.get("Name").unwrap_or(entry).as_str())
        .map(str::trim)
        .filter(|name| !name.is_empty() && !name.contains('|'))
        .map(str::to_string)
        .collect();
    ratings.dedup();
    ratings
}

/// `items` by last played date, newest first, each once, at most `limit`.
fn newest_played(mut items: Vec<BaseItem>, limit: usize) -> Vec<BaseItem> {
    let played_at = |item: &BaseItem| {
        item.user_data
            .as_ref()
            .and_then(|data| data.last_played_date.clone())
            .unwrap_or_default()
    };
    // ISO 8601 dates in UTC sort as text.
    items.sort_by_key(|item| std::cmp::Reverse(played_at(item)));
    let mut seen = std::collections::HashSet::new();
    items.retain(|item| seen.insert(item.id.clone()) && !played_at(item).is_empty());
    items.truncate(limit);
    items
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::emby::models::UserItemData;

    fn episode() -> BaseItem {
        BaseItem {
            id: "ep".into(),
            name: "The Duel".into(),
            item_type: "Episode".into(),
            series_id: Some("series".into()),
            series_primary_image_tag: Some("sp".into()),
            parent_backdrop_item_id: Some("series".into()),
            parent_backdrop_image_tags: vec!["sb".into()],
            index_number: Some(4),
            parent_index_number: Some(1),
            run_time_ticks: Some(1000),
            ..Default::default()
        }
    }

    #[test]
    fn query_string_encodes_search_terms() {
        let query = ItemQuery {
            search_term: Some("Akujo & co".into()),
            include_types: Some("Movie,Series"),
            recursive: true,
            limit: 50,
            ..Default::default()
        };
        let qs = query.to_query_string();
        assert!(qs.contains("SearchTerm=Akujo%20%26%20co"));
        assert!(qs.contains("IncludeItemTypes=Movie,Series"));
        assert!(qs.contains("Recursive=true"));
        assert!(qs.contains("Limit=50"));
        assert!(!qs.contains("ParentId"));
        // Searches keep Emby's relevance order.
        assert!(!qs.contains("SortBy"));
        let listing = ItemQuery::default().to_query_string();
        assert!(listing.contains("SortBy=SortName&SortOrder=Ascending"));
    }

    #[test]
    fn item_names_path_is_names_only() {
        let path = item_names_path("u1", "Movie,Series");
        assert!(path.starts_with("/emby/Users/u1/Items?Recursive=true"));
        assert!(path.contains("IncludeItemTypes=Movie,Series"));
        assert!(path.contains("EnableImages=false"));
        assert!(path.ends_with("Fields="));
        assert!(!path.contains("Limit"));
    }

    #[test]
    fn query_string_carries_sort_and_filters() {
        let query = ItemQuery {
            sort_by: Some("DateCreated"),
            descending: true,
            filters: vec!["IsFavorite", "IsUnplayed"],
            genre_id: Some("7424".into()),
            ..Default::default()
        };
        let qs = query.to_query_string();
        assert!(qs.contains("SortBy=DateCreated&SortOrder=Descending"));
        assert!(qs.contains("Filters=IsFavorite,IsUnplayed"));
        assert!(qs.contains("GenreIds=7424"));
        assert!(!qs.contains("TagIds"));
        for param in ["Years=", "IsHD=", "HasSubtitles=", "OfficialRatings="] {
            assert!(!qs.contains(param));
        }
    }

    #[test]
    fn query_string_carries_extra_filters() {
        let query = ItemQuery {
            years: Some("2010,2011".into()),
            is_hd: Some(false),
            has_subtitles: Some(true),
            official_ratings: Some("PG-13".into()),
            ..Default::default()
        };
        let qs = query.to_query_string();
        assert!(qs.contains("Years=2010,2011"));
        assert!(qs.contains("IsHD=false"));
        assert!(qs.contains("HasSubtitles=true"));
        assert!(qs.contains("OfficialRatings=PG-13"));
        let multi = ItemQuery {
            official_ratings: Some("TV-MA|R".into()),
            ..Default::default()
        };
        assert!(
            multi
                .to_query_string()
                .contains("OfficialRatings=TV-MA%7CR")
        );
    }

    #[test]
    fn official_ratings_reply_is_parsed_defensively() {
        use serde_json::json;
        let reply = json!({"Items": [{"Name": "M"}, {"Name": " XXX "}, {"Name": ""}, {"Id": 3}],
                           "TotalRecordCount": 4});
        assert_eq!(parse_official_ratings(&reply), ["M", "XXX"]);
        assert_eq!(parse_official_ratings(&json!(["PG", "R"])), ["PG", "R"]);
        assert!(parse_official_ratings(&json!({"Items": []})).is_empty());
        assert!(parse_official_ratings(&json!("nope")).is_empty());
    }

    #[test]
    fn image_path_includes_size_and_tag() {
        let path = image_path_at(&image("abc", ImageKind::Backdrop, "t1"), 1280, 80);
        assert_eq!(
            path,
            "/emby/Items/abc/Images/Backdrop?maxWidth=1280&tag=t1&quality=80"
        );
        let best = image_path_at(&image("abc", ImageKind::Backdrop, "t1"), 1280, 100);
        assert!(best.ends_with("&quality=100"));
        let server = image_path_at(&image("abc", ImageKind::Backdrop, "t1"), 1280, 0);
        assert_eq!(
            server,
            "/emby/Items/abc/Images/Backdrop?maxWidth=1280&tag=t1"
        );
    }

    #[test]
    fn episode_without_images_falls_back_to_series_art() {
        let ep = episode();
        assert_eq!(ep.poster(), Some(image("series", ImageKind::Primary, "sp")));
        assert_eq!(
            ep.backdrop(),
            Some(image("series", ImageKind::Backdrop, "sb"))
        );
        assert_eq!(ep.landscape(), ep.backdrop());
    }

    #[test]
    fn episode_still_wins_for_landscape_cards() {
        let mut ep = episode();
        ep.image_tags.insert("Primary".into(), "own".into());
        assert_eq!(ep.landscape(), Some(image("ep", ImageKind::Primary, "own")));
        // Portrait slots still get the series poster, not the cropped still.
        assert_eq!(ep.poster(), Some(image("series", ImageKind::Primary, "sp")));
    }

    #[test]
    fn series_art_skips_the_episode_still() {
        let mut ep = episode();
        ep.image_tags.insert("Primary".into(), "still".into());
        // No series thumb: falls back to the series backdrop.
        assert_eq!(
            ep.series_landscape(),
            Some(image("series", ImageKind::Backdrop, "sb"))
        );
        ep.parent_thumb_item_id = Some("series".into());
        ep.parent_thumb_image_tag = Some("st".into());
        assert_eq!(
            ep.series_landscape(),
            Some(image("series", ImageKind::Thumb, "st"))
        );
        assert_eq!(
            ep.landscape(),
            Some(image("ep", ImageKind::Primary, "still"))
        );
    }

    #[test]
    fn rewatched_items_resume_too() {
        let mut ep = episode();
        ep.user_data = Some(UserItemData {
            playback_position_ticks: 250,
            ..Default::default()
        });
        assert_eq!(ep.progress(), Some(0.25));
        assert_eq!(ep.resume_ticks(), 250);
        // Watched before, stopped partway through a rewatch.
        ep.user_data.as_mut().unwrap().played = true;
        assert_eq!(ep.progress(), Some(0.25));
        assert_eq!(ep.resume_ticks(), 250);
        // Watched to the end: Emby resets the position.
        ep.user_data.as_mut().unwrap().playback_position_ticks = 0;
        assert_eq!(ep.resume_ticks(), 0);
    }

    #[test]
    fn episode_label_formats_season_and_episode() {
        assert_eq!(episode().episode_label(), "S1:E4 · The Duel");
        let movie = BaseItem {
            name: "Heat".into(),
            item_type: "Movie".into(),
            index_number: Some(2),
            ..Default::default()
        };
        assert_eq!(movie.episode_label(), "Heat");
    }

    #[test]
    fn history_merges_newest_first_without_duplicates() {
        let item = |id: &str, played: Option<&str>| BaseItem {
            id: id.into(),
            user_data: Some(crate::emby::models::UserItemData {
                last_played_date: played.map(Into::into),
                ..Default::default()
            }),
            ..Default::default()
        };
        let merged = super::newest_played(
            vec![
                item("a", Some("2026-10-01T10:00:00Z")),
                item("b", Some("2026-10-03T09:00:00Z")),
                item("a", Some("2026-10-01T10:00:00Z")),
                item("never", None),
                item("c", Some("2026-10-02T09:00:00Z")),
            ],
            10,
        );
        let ids: Vec<&str> = merged.iter().map(|i| i.id.as_str()).collect();
        assert_eq!(ids, ["b", "c", "a"]);
    }
}
