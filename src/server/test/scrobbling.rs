use std::path::PathBuf;
use std::time::Duration;

use http::{Method, Request, StatusCode};
use serde::Serialize;
use serde_json::Value;

use crate::app::scrobble::mock::{eventually, Server, OTHER_TOKEN, TOKEN};
use crate::server::dto;
use crate::server::test::{constants::*, protocol, ServiceType, TestService};
use crate::test_name;

fn request<T: Serialize>(method: Method, endpoint: &str, body: T) -> Request<T> {
	Request::builder()
		.method(method)
		.uri(format!("/api{endpoint}"))
		.body(body)
		.unwrap()
}

fn connect(key: &str) -> Request<dto::ScrobblingKey> {
	let key = key.to_owned();
	request(Method::PUT, "/scrobbling", dto::ScrobblingKey { key })
}

fn song_path() -> PathBuf {
	PathBuf::from_iter([TEST_MOUNT_NAME, "Khemmis", "Hunted", "02 - Candlelight.mp3"])
}

async fn get_status(service: &mut ServiceType) -> dto::Scrobbling {
	let request = request(Method::GET, "/scrobbling", ());
	let response = service.fetch_json::<_, dto::Scrobbling>(&request).await;
	assert_eq!(response.status(), StatusCode::OK);
	response.into_body()
}

async fn make_service(test_name: &str) -> (ServiceType, Server) {
	let server = Server::start().await;
	let mut service = ServiceType::new(test_name).await;
	service.complete_initial_setup().await;
	service.login_admin().await;
	service.index().await;
	service.login().await;
	assert_eq!(get_status(&mut service).await.server, None);

	// The server can only be set in the configuration file
	let config_path = format!("test-output/{test_name}/polaris.toml");
	let config = std::fs::read_to_string(&config_path).unwrap();
	let config = format!("listenbrainz_url = \"{}/1/\"\n{config}", server.url);
	std::fs::write(config_path, config).unwrap();
	for _ in 0..100 {
		if get_status(&mut service).await.server.is_some() {
			return (service, server);
		}
		tokio::time::sleep(Duration::from_millis(100)).await;
	}
	panic!("Server did not pick up the configuration");
}

#[tokio::test]
async fn requires_auth() {
	let mut service = ServiceType::new(&test_name!()).await;
	service.complete_initial_setup().await;
	let response = service
		.fetch(&request(Method::GET, "/scrobbling", ()))
		.await;
	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
	let response = service.fetch(&connect(TOKEN)).await;
	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
	let listens = Vec::<dto::Listen>::new();
	let response = service
		.fetch(&request(Method::POST, "/listens", listens))
		.await;
	assert_eq!(response.status(), StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn cannot_connect_without_server() {
	let mut service = ServiceType::new(&test_name!()).await;
	service.complete_initial_setup().await;
	service.login().await;
	let response = service.fetch(&connect(TOKEN)).await;
	assert_eq!(response.status(), StatusCode::NOT_IMPLEMENTED);
}

#[tokio::test]
async fn golden_path() {
	let (mut service, server) = make_service(&test_name!()).await;

	let response = service.fetch(&connect("nope")).await;
	assert_eq!(response.status(), StatusCode::BAD_REQUEST);
	let response = service.fetch(&connect(TOKEN)).await;
	assert_eq!(response.status(), StatusCode::OK);
	let status = get_status(&mut service).await;
	assert!(status.is_connected && !status.is_rejected);
	assert!(server.url.ends_with(status.server.as_deref().unwrap()));

	let playing = dto::NowPlaying {
		path: song_path(),
		position: None,
	};
	let response = service
		.fetch(&request(Method::PUT, "/now_playing", playing))
		.await;
	assert_eq!(response.status(), StatusCode::OK);
	eventually(|| server.now_playing(TOKEN).len() == 1).await;

	let listens = [song_path(), "root/gone.mp3".into()]
		.map(|path| dto::Listen {
			path,
			listened_at: 1_700_000_000,
		})
		.to_vec();
	let response = service
		.fetch(&request(Method::POST, "/listens", listens))
		.await;
	assert_eq!(response.status(), StatusCode::OK);
	eventually(|| server.listens(TOKEN).len() == 1).await;

	// The other user is not affected
	service.login_admin().await;
	assert!(!get_status(&mut service).await.is_connected);

	service.login().await;
	let response = service
		.fetch(&request(Method::DELETE, "/scrobbling", ()))
		.await;
	assert_eq!(response.status(), StatusCode::OK);
	assert!(!get_status(&mut service).await.is_connected);
}

#[tokio::test]
async fn does_not_reveal_keys() {
	let test_name = test_name!();
	let (mut service, _server) = make_service(&test_name).await;
	service.fetch(&connect(TOKEN)).await;

	let bodies = [
		service
			.fetch_bytes(&request(Method::GET, "/scrobbling", ()))
			.await,
		{
			service.login_admin().await;
			service.fetch_bytes(&protocol::list_users()).await
		},
	];
	for body in bodies {
		assert!(!String::from_utf8_lossy(body.body()).contains(TOKEN));
	}
}

#[tokio::test]
async fn accepts_scrobbles_of_subsonic_clients() {
	let (mut service, server) = make_service(&test_name!()).await;
	service.fetch(&connect(OTHER_TOKEN)).await;

	async fn call(service: &mut ServiceType, endpoint: &str, params: &[(&str, &str)]) -> Value {
		let mut all_params = vec![
			("u", TEST_USERNAME),
			("p", TEST_PASSWORD),
			("v", "1.16.1"),
			("c", "polaris-tests"),
			("f", "json"),
		];
		all_params.extend_from_slice(params);
		let request = protocol::subsonic(endpoint, &all_params);
		let response = service.fetch_json::<_, Value>(&request).await;
		response.into_body()["subsonic-response"].clone()
	}

	let user = call(&mut service, "getUser", &[]).await;
	assert_eq!(user["user"]["scrobblingEnabled"], true);

	let found = call(&mut service, "search3", &[("query", "Candlelight")]).await;
	let id = found["searchResult3"]["song"][0]["id"].as_str().unwrap();

	let params = [("id", id), ("submission", "false")];
	assert_eq!(
		call(&mut service, "scrobble", &params).await["status"],
		"ok"
	);
	eventually(|| server.now_playing(OTHER_TOKEN).len() == 1).await;
	assert!(server.listens(OTHER_TOKEN).is_empty());

	let params = [
		("id", id),
		("time", "1700000000123"),
		("id", id),
		("time", "1700000300000"),
	];
	assert_eq!(
		call(&mut service, "scrobble", &params).await["status"],
		"ok"
	);
	eventually(|| server.listens(OTHER_TOKEN).len() == 2).await;
	let times = server
		.listens(OTHER_TOKEN)
		.iter()
		.map(|l| l["listened_at"].as_i64().unwrap())
		.collect::<Vec<_>>();
	assert_eq!(times, [1_700_000_000, 1_700_000_300]);
}
