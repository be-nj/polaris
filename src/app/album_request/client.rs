//! Speaks the API of DroppedNeedle (<https://github.com/DroppedNeedle/DroppedNeedle>).

use std::collections::HashMap;
use std::time::Duration;

use serde::de::DeserializeOwned;
use serde::Deserialize;
use serde_json::{json, Value};
use tokio::task::spawn_blocking;

use super::{CatalogAlbum, CatalogSong, Outcome, Progress, Status};
use crate::app::{config, Error};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_SIZE: u64 = 10 * 1024 * 1024;

#[derive(Clone)]
pub struct Client {
	config_manager: config::Manager,
	agent: ureq::Agent,
}

pub struct Artist {
	pub id: String,
	pub name: String,
}

pub struct SearchResults {
	pub artists: Vec<Artist>,
	/// With how well they match, from 0 to 100
	pub albums: Vec<(CatalogAlbum, i64)>,
}

pub enum RequestState {
	Active(Progress),
	Finished(Outcome, Option<String>),
}

struct Response {
	status: u16,
	body: Vec<u8>,
}

impl Response {
	fn parse<T: DeserializeOwned>(&self) -> Result<T, Error> {
		if self.status >= 400 {
			return Err(self.error());
		}
		serde_json::from_slice(&self.body)
			.map_err(|e| Error::DroppedneedleUnreachable(format!("unexpected answer: {e}")))
	}

	fn error(&self) -> Error {
		match self.status {
			401 | 403 => Error::DroppedneedleKeyRejected,
			404 => Error::CatalogAlbumNotFound,
			status => {
				Error::DroppedneedleUnreachable(format!("unexpected answer with status {status}"))
			}
		}
	}
}

#[derive(Deserialize)]
struct ApiSearchResults {
	artists: Vec<ApiSearchResult>,
	albums: Vec<ApiSearchResult>,
}

#[derive(Deserialize)]
struct ApiSearchResult {
	musicbrainz_id: Option<String>,
	title: String,
	artist: Option<String>,
	year: Option<i64>,
	type_info: Option<String>,
	score: i64,
}

#[derive(Deserialize)]
struct ApiReleases {
	albums: Vec<ApiRelease>,
	eps: Vec<ApiRelease>,
}

#[derive(Deserialize)]
struct ApiRelease {
	id: String,
	title: Option<String>,
	year: Option<i64>,
}

#[derive(Deserialize)]
struct ApiAlbum {
	title: String,
	artist_name: String,
	year: Option<i64>,
}

#[derive(Deserialize)]
struct ApiTracks {
	tracks: Vec<ApiTrack>,
}

#[derive(Deserialize)]
struct ApiTrack {
	disc_number: i64,
	position: i64,
	title: String,
	/// In milliseconds
	length: Option<i64>,
}

#[derive(Deserialize)]
struct ApiRequests {
	items: Vec<ApiRequest>,
}

#[derive(Deserialize)]
struct ApiRequest {
	musicbrainz_id: String,
	request_kind: String,
	status: String,
	task_state: Option<String>,
	waiting_reason: Option<String>,
	progress: Option<f64>,
	/// In seconds since the Unix epoch
	eta: Option<i64>,
	error_message: Option<String>,
}

impl From<&ApiRequest> for RequestState {
	fn from(r: &ApiRequest) -> Self {
		let outcome = match r.status.as_str() {
			"imported" => Outcome::Complete,
			"incomplete" => Outcome::Incomplete,
			"failed" | "rejected" | "cancelled" | "cancelling" => Outcome::Failed,
			_ => Outcome::Unfinished,
		};
		if outcome != Outcome::Unfinished {
			return Self::Finished(outcome, r.error_message.clone());
		}
		let status = match r.task_state.as_deref() {
			_ if r.status == "awaiting_approval" => Status::NeedsReview,
			Some("awaiting_review") => Status::NeedsReview,
			_ if r.waiting_reason.is_some() => Status::Waiting,
			Some("queued") => Status::Waiting,
			Some("downloading") => Status::Downloading,
			Some("importing") => Status::Adding,
			_ => Status::Searching,
		};
		let is_downloading = status == Status::Downloading;
		Self::Active(Progress {
			status,
			percent: r
				.progress
				.filter(|_| is_downloading)
				.map(|p| p.clamp(0.0, 100.0) as u8),
			completes_at: r.eta.filter(|_| is_downloading),
		})
	}
}

impl Client {
	pub fn new(config_manager: config::Manager) -> Self {
		let agent = ureq::Agent::config_builder()
			.timeout_global(Some(REQUEST_TIMEOUT))
			.http_status_as_error(false)
			// Usually leads to a login page, and would send the key to another address
			.max_redirects(0)
			.build()
			.into();
		Self {
			config_manager,
			agent,
		}
	}

	pub async fn search(&self, query: &str) -> Result<SearchResults, Error> {
		let query = [
			("q", query),
			("buckets", "artists,albums"),
			("limit_artists", "5"),
			("limit_albums", "25"),
		];
		let results: ApiSearchResults = self.get("/search", &query).await?.parse()?;
		let artists = results
			.artists
			.into_iter()
			.filter_map(|a| {
				Some(Artist {
					id: a.musicbrainz_id?,
					name: a.title,
				})
			})
			.collect();
		let albums = results
			.albums
			.into_iter()
			.filter(|a| {
				let kind = a.type_info.as_deref().unwrap_or_default();
				kind.starts_with("Album") || kind.starts_with("EP")
			})
			.filter_map(|a| {
				let album = CatalogAlbum {
					id: a.musicbrainz_id?,
					title: a.title,
					artist: a.artist?,
					year: a.year,
				};
				Some((album, a.score))
			})
			.collect();
		Ok(SearchResults { artists, albums })
	}

	pub async fn get_artist_albums(&self, artist: &Artist) -> Result<Vec<CatalogAlbum>, Error> {
		let path = format!("/artists/{}/releases", validate_id(&artist.id)?);
		let releases: ApiReleases = self.get(&path, &[("limit", "100")]).await?.parse()?;
		Ok(releases
			.albums
			.into_iter()
			.chain(releases.eps)
			.filter_map(|r| {
				Some(CatalogAlbum {
					id: r.id,
					title: r.title?,
					artist: artist.name.clone(),
					year: r.year,
				})
			})
			.collect())
	}

	pub async fn get_album(&self, id: &str) -> Result<CatalogAlbum, Error> {
		let path = format!("/albums/{}/basic", validate_id(id)?);
		let album: ApiAlbum = self.get(&path, &[]).await?.parse()?;
		Ok(CatalogAlbum {
			id: id.to_owned(),
			title: album.title,
			artist: album.artist_name,
			year: album.year,
		})
	}

	pub async fn get_songs(&self, album_id: &str) -> Result<Vec<CatalogSong>, Error> {
		let path = format!("/albums/{}/tracks", validate_id(album_id)?);
		let tracks: ApiTracks = self.get(&path, &[]).await?.parse()?;
		Ok(tracks
			.tracks
			.into_iter()
			.map(|t| CatalogSong {
				disc_number: t.disc_number,
				track_number: t.position,
				title: t.title,
				duration_seconds: t.length.map(|l| l / 1000),
			})
			.collect())
	}

	pub async fn get_cover(&self, album_id: &str) -> Result<(Vec<u8>, &'static str), Error> {
		let path = format!("/covers/release-group/{}", validate_id(album_id)?);
		let response = self.get(&path, &[("size", "500")]).await?;
		// Status 202 means that the cover is still being fetched
		let content_type = match image::guess_format(&response.body) {
			_ if response.status == 202 => return Err(Error::CatalogCoverNotFound),
			_ if response.status >= 400 => return Err(response.error()),
			Ok(image::ImageFormat::Jpeg) => "image/jpeg",
			Ok(image::ImageFormat::Png) => "image/png",
			Ok(image::ImageFormat::WebP) => "image/webp",
			_ => return Err(Error::CatalogCoverNotFound),
		};
		Ok((response.body, content_type))
	}

	pub async fn request(&self, album: &CatalogAlbum) -> Result<(), Error> {
		let body = json!({
			"musicbrainz_id": album.id,
			"album": album.title,
			"artist": album.artist,
			"year": album.year,
		});
		let response = self
			.call("POST", "/requests/albums", &[], Some(body))
			.await?;
		let answer: Value = response.parse()?;
		match answer["success"].as_bool() {
			Some(true) => Ok(()),
			_ => Err(Error::DroppedneedleUnreachable(
				answer["message"]
					.as_str()
					.unwrap_or("unexpected answer")
					.to_owned(),
			)),
		}
	}

	/// Does nothing if the request is already over
	pub async fn cancel(&self, album_id: &str) -> Result<(), Error> {
		let path = format!("/requests/active/{}", validate_id(album_id)?);
		let response = self.call("DELETE", &path, &[], None).await?;
		match response.status {
			200..=299 | 404 | 409 => Ok(()),
			_ => Err(response.error()),
		}
	}

	pub async fn get_active_requests(&self) -> Result<HashMap<String, RequestState>, Error> {
		self.get_requests("/requests/active", &[]).await
	}

	pub async fn get_finished_requests(&self) -> Result<HashMap<String, RequestState>, Error> {
		let query = [("page_size", "100"), ("kind", "album")];
		self.get_requests("/requests/history", &query).await
	}

	async fn get_requests(
		&self,
		path: &str,
		query: &[(&str, &str)],
	) -> Result<HashMap<String, RequestState>, Error> {
		let requests: ApiRequests = self.get(path, query).await?.parse()?;
		Ok(requests
			.items
			.iter()
			.filter(|r| r.request_kind == "album")
			.map(|r| (r.musicbrainz_id.clone(), r.into()))
			.collect())
	}

	async fn get(&self, path: &str, query: &[(&str, &str)]) -> Result<Response, Error> {
		self.call("GET", path, query, None).await
	}

	async fn call(
		&self,
		method: &str,
		path: &str,
		query: &[(&str, &str)],
		body: Option<Value>,
	) -> Result<Response, Error> {
		let (url, key) = self
			.config_manager
			.get_droppedneedle()
			.await
			.ok_or(Error::DroppedneedleNotConfigured)?;

		let mut uri = format!("{url}/api/v3{path}");
		if !query.is_empty() {
			let query = form_urlencoded::Serializer::new(String::new())
				.extend_pairs(query)
				.finish();
			uri = format!("{uri}?{query}");
		}
		let request = http::Request::builder()
			.method(method)
			.uri(uri)
			.header("X-Api-Key", key)
			.header("Content-Type", "application/json")
			.body(body.map(|b| b.to_string()).unwrap_or_default())
			.map_err(|e| Error::DroppedneedleUnreachable(e.to_string()))?;

		let agent = self.agent.clone();
		spawn_blocking(move || {
			let mut response = match request.method().as_str() {
				"POST" => agent.run(request),
				_ => agent.run(request.map(|_| ())),
			}?;
			let status = response.status().as_u16();
			let body = response
				.body_mut()
				.with_config()
				.limit(MAX_RESPONSE_SIZE)
				.read_to_vec()?;
			Ok(Response { status, body })
		})
		.await?
		.map_err(|e: ureq::Error| Error::DroppedneedleUnreachable(e.to_string()))
	}
}

/// IDs come from clients and end up in the address of requests: only let UUIDs through
fn validate_id(id: &str) -> Result<&str, Error> {
	let is_valid = id.len() == 36
		&& id.char_indices().all(|(i, c)| match i {
			8 | 13 | 18 | 23 => c == '-',
			_ => c.is_ascii_hexdigit(),
		});
	is_valid.then_some(id).ok_or(Error::CatalogAlbumNotFound)
}
