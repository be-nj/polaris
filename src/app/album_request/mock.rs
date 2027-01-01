//! Stands in for a DroppedNeedle server.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{delete, get, post};
use axum::{Json, Router};
use http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

pub const KEY: &str = "dnk_valid-key";

/// This album is in the test collection, the others are not
pub const HUNTED: &str = "00000000-0000-0000-0000-000000000001";
pub const ABSOLUTION: &str = "00000000-0000-0000-0000-000000000002";
pub const DESOLATION: &str = "00000000-0000-0000-0000-000000000003";
/// By another artist
pub const ROMANCE: &str = "00000000-0000-0000-0000-000000000004";
const KHEMMIS: &str = "00000000-0000-0000-0000-00000000000a";

const ALBUMS: [(&str, &str, &str, i64); 4] = [
	(HUNTED, "Hunted", "Khemmis", 2016),
	(ABSOLUTION, "Absolution", "Khemmis", 2015),
	(DESOLATION, "Desolation", "Khemmis", 2018),
	(ROMANCE, "Khemmis Romance", "Someone Else", 2001),
];

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Behavior {
	Normal,
	Unavailable,
	/// Sends every request to a login page, as a proxy in front of the server would
	LoginPage,
	RejectKeys,
}

#[derive(Clone)]
pub struct Server {
	pub url: String,
	behavior: Arc<Mutex<Behavior>>,
	/// By album ID, in the form the API returns them
	requests: Arc<Mutex<HashMap<String, Value>>>,
	num_accepted: Arc<Mutex<usize>>,
}

impl Server {
	pub async fn start() -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let server = Self {
			url: format!("http://{}", listener.local_addr().unwrap()),
			behavior: Arc::new(Mutex::new(Behavior::Normal)),
			requests: Arc::default(),
			num_accepted: Arc::default(),
		};
		let api = Router::new()
			.route("/search", get(search))
			.route("/artists/{id}/releases", get(releases))
			.route("/albums/{id}/basic", get(album))
			.route("/albums/{id}/tracks", get(tracks))
			.route("/covers/release-group/{id}", get(cover))
			.route("/requests/albums", post(request))
			.route("/requests/active", get(active))
			.route("/requests/active/{id}", delete(cancel))
			.route("/requests/history", get(history))
			.layer(axum::middleware::from_fn_with_state(
				server.clone(),
				intercept,
			))
			.with_state(server.clone());
		let router = Router::new()
			.nest("/api/v3", api)
			.route("/login", get(async || "Please sign in"));
		tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		server
	}

	pub fn set_behavior(&self, behavior: Behavior) {
		*self.behavior.lock().unwrap() = behavior;
	}

	/// Changes fields of a request
	pub fn update(&self, album_id: &str, fields: Value) {
		let mut requests = self.requests.lock().unwrap();
		let request = requests.get_mut(album_id).unwrap();
		for (name, value) in fields.as_object().unwrap() {
			request[name] = value.clone();
		}
	}

	pub fn forget(&self, album_id: &str) {
		self.requests.lock().unwrap().remove(album_id);
	}

	pub fn status(&self, album_id: &str) -> Option<String> {
		let requests = self.requests.lock().unwrap();
		Some(requests.get(album_id)?["status"].as_str()?.to_owned())
	}

	pub fn num_accepted(&self) -> usize {
		*self.num_accepted.lock().unwrap()
	}

	fn list(&self, is_listed: impl Fn(&str) -> bool) -> Response {
		let requests = self.requests.lock().unwrap();
		let items = requests
			.values()
			.filter(|r| is_listed(r["status"].as_str().unwrap()))
			.collect::<Vec<_>>();
		Json(json!({ "items": items })).into_response()
	}
}

fn is_active(status: &str) -> bool {
	["pending", "queued", "downloading", "awaiting_approval"].contains(&status)
}

async fn intercept(
	State(server): State<Server>,
	headers: HeaderMap,
	request: axum::extract::Request,
	next: axum::middleware::Next,
) -> Response {
	let behavior = *server.behavior.lock().unwrap();
	let has_key = headers.get("X-Api-Key").is_some_and(|k| k == KEY);
	match behavior {
		Behavior::Unavailable => StatusCode::SERVICE_UNAVAILABLE.into_response(),
		Behavior::LoginPage => Redirect::to("/login").into_response(),
		Behavior::RejectKeys => StatusCode::UNAUTHORIZED.into_response(),
		Behavior::Normal if !has_key => StatusCode::UNAUTHORIZED.into_response(),
		Behavior::Normal => next.run(request).await,
	}
}

async fn search(Query(query): Query<HashMap<String, String>>) -> Response {
	let query = query["q"].to_lowercase();
	let artists = match "khemmis".contains(&query) {
		true => vec![json!({ "musicbrainz_id": KHEMMIS, "title": "KHEMMIS", "score": 100 })],
		false => vec![],
	};
	let albums = ALBUMS
		.iter()
		.filter(|(_, title, artist, _)| {
			format!("{artist} {title} {artist}")
				.to_lowercase()
				.contains(&query)
		})
		.flat_map(|(id, title, artist, year)| {
			let result = |id: &str, kind: &str, score: i64| {
				json!({
					"musicbrainz_id": id,
					"title": title,
					"artist": artist,
					"year": year,
					"type_info": kind,
					"score": score,
				})
			};
			[
				result(id, "Album", 90),
				result("00000000-0000-0000-0000-0000000000f0", "Single", 90),
				result("00000000-0000-0000-0000-0000000000f1", "Album", 10),
			]
		})
		.collect::<Vec<_>>();
	Json(json!({ "artists": artists, "albums": albums })).into_response()
}

async fn releases(Path(id): Path<String>) -> Response {
	assert_eq!(id, KHEMMIS);
	let albums = ALBUMS
		.iter()
		.filter(|(_, _, artist, _)| *artist == "Khemmis")
		.map(|(id, title, _, year)| json!({ "id": id, "title": title, "year": year }))
		.collect::<Vec<_>>();
	Json(json!({ "albums": albums, "eps": [], "singles": [] })).into_response()
}

async fn album(Path(id): Path<String>) -> Response {
	match ALBUMS.iter().find(|a| a.0 == id) {
		None => StatusCode::NOT_FOUND.into_response(),
		Some((_, title, artist, year)) => {
			Json(json!({ "title": title, "artist_name": artist, "year": year })).into_response()
		}
	}
}

async fn tracks(Path(id): Path<String>) -> Response {
	match ALBUMS.iter().any(|a| a.0 == id) {
		false => StatusCode::NOT_FOUND.into_response(),
		true => Json(json!({ "tracks": [
			{ "disc_number": 1, "position": 1, "title": "Torn Asunder", "length": 421500 },
			{ "disc_number": 1, "position": 2, "title": "Ash, Cinder, Smoke", "length": null },
		] }))
		.into_response(),
	}
}

async fn cover(Path(id): Path<String>) -> Response {
	match id.as_str() {
		ABSOLUTION => b"\xff\xd8\xff\xe0 not much of an image".into_response(),
		DESOLATION => StatusCode::ACCEPTED.into_response(),
		ROMANCE => "<script>alert()</script>".into_response(),
		_ => StatusCode::NOT_FOUND.into_response(),
	}
}

async fn request(State(server): State<Server>, Json(body): Json<Value>) -> Response {
	let id = body["musicbrainz_id"].as_str().unwrap();
	let request = json!({
		"musicbrainz_id": id,
		"request_kind": "album",
		"status": "pending",
		"task_state": "searching",
	});
	let mut requests = server.requests.lock().unwrap();
	requests.insert(id.to_owned(), request);
	*server.num_accepted.lock().unwrap() += 1;
	(StatusCode::ACCEPTED, Json(json!({ "success": true }))).into_response()
}

async fn active(State(server): State<Server>) -> Response {
	server.list(is_active)
}

async fn history(State(server): State<Server>) -> Response {
	server.list(|s| !is_active(s))
}

async fn cancel(State(server): State<Server>, Path(id): Path<String>) -> Response {
	if !server.status(&id).is_some_and(|s| is_active(&s)) {
		return StatusCode::NOT_FOUND.into_response();
	}
	server.update(&id, json!({ "status": "cancelled" }));
	Json(json!({ "success": true })).into_response()
}
