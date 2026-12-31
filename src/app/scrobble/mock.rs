//! Stands in for a server which speaks the ListenBrainz protocol.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::State;
use axum::response::{IntoResponse, Redirect, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use http::{HeaderMap, StatusCode};
use serde_json::{json, Value};

pub const TOKEN: &str = "valid-token";
pub const OTHER_TOKEN: &str = "other-valid-token";

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Behavior {
	Normal,
	Unavailable,
	/// Sends every request to a login page, as a proxy in front of the server would
	LoginPage,
	/// No longer accepts any token
	RejectTokens,
	/// Accepts anything but songs with this title
	RefuseTitle(&'static str),
}

#[derive(Clone)]
pub struct Server {
	pub url: String,
	behavior: Arc<Mutex<Behavior>>,
	/// Accepted submissions, along with the token they came with
	submissions: Arc<Mutex<Vec<(String, Value)>>>,
	num_requests: Arc<Mutex<usize>>,
}

impl Server {
	pub async fn start() -> Self {
		let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
		let server = Self {
			url: format!("http://{}", listener.local_addr().unwrap()),
			behavior: Arc::new(Mutex::new(Behavior::Normal)),
			submissions: Arc::default(),
			num_requests: Arc::default(),
		};
		let router = Router::new()
			.route("/1/validate-token", get(validate_token))
			.route("/1/submit-listens", post(submit_listens))
			.route("/login", get(async || "Please sign in"))
			.with_state(server.clone());
		tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
		server
	}

	pub fn set_behavior(&self, behavior: Behavior) {
		*self.behavior.lock().unwrap() = behavior;
	}

	/// Listens accepted from the holder of a token, in the order they came in
	pub fn listens(&self, token: &str) -> Vec<Value> {
		self.entries(token, |t| t != "playing_now")
	}

	pub fn now_playing(&self, token: &str) -> Vec<Value> {
		self.entries(token, |t| t == "playing_now")
	}

	fn entries(&self, token: &str, is_type: impl Fn(&str) -> bool) -> Vec<Value> {
		let submissions = self.submissions.lock().unwrap();
		submissions
			.iter()
			.filter(|(t, d)| t == token && is_type(d["listen_type"].as_str().unwrap()))
			.flat_map(|(_, d)| d["payload"].as_array().unwrap().clone())
			.collect()
	}

	pub fn num_requests(&self) -> usize {
		*self.num_requests.lock().unwrap()
	}

	fn intercept(&self) -> Option<Response> {
		*self.num_requests.lock().unwrap() += 1;
		match *self.behavior.lock().unwrap() {
			Behavior::Unavailable => Some(StatusCode::SERVICE_UNAVAILABLE.into_response()),
			Behavior::LoginPage => Some(Redirect::to("/login").into_response()),
			_ => None,
		}
	}

	fn authenticate(&self, headers: &HeaderMap) -> Option<String> {
		if *self.behavior.lock().unwrap() == Behavior::RejectTokens {
			return None;
		}
		let header = headers.get("Authorization")?.to_str().unwrap();
		let token = header.strip_prefix("Token ")?;
		[TOKEN, OTHER_TOKEN]
			.contains(&token)
			.then(|| token.to_owned())
	}
}

async fn validate_token(State(server): State<Server>, headers: HeaderMap) -> Response {
	if let Some(response) = server.intercept() {
		return response;
	}
	let valid = server.authenticate(&headers).is_some();
	Json(json!({ "code": 200, "valid": valid })).into_response()
}

async fn submit_listens(
	State(server): State<Server>,
	headers: HeaderMap,
	Json(document): Json<Value>,
) -> Response {
	if let Some(response) = server.intercept() {
		return response;
	}
	let Some(token) = server.authenticate(&headers) else {
		return StatusCode::UNAUTHORIZED.into_response();
	};
	if let Behavior::RefuseTitle(title) = *server.behavior.lock().unwrap() {
		let payload = document["payload"].as_array().unwrap();
		if payload
			.iter()
			.any(|l| l["track_metadata"]["track_name"] == title)
		{
			let error = json!({ "code": 400, "error": "Bad title" });
			return (StatusCode::BAD_REQUEST, Json(error)).into_response();
		}
	}
	server.submissions.lock().unwrap().push((token, document));
	Json(json!({ "status": "ok" })).into_response()
}

/// Waits for something to happen in the background
pub async fn eventually(condition: impl Fn() -> bool) {
	for _ in 0..200 {
		if condition() {
			return;
		}
		tokio::time::sleep(Duration::from_millis(25)).await;
	}
	panic!("This did not happen in time");
}
