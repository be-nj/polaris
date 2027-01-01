use std::time::Duration;

use http::{Method, Request, StatusCode};
use serde_json::json;

use crate::app::album_request::mock::{Behavior, Server, ABSOLUTION, HUNTED, KEY};
use crate::server::dto::{self, AlbumRequestStatus};
use crate::server::test::{ServiceType, TestService};
use crate::test_name;

fn request(method: Method, endpoint: &str) -> Request<()> {
	Request::builder()
		.method(method)
		.uri(format!("/api{endpoint}"))
		.body(())
		.unwrap()
}

async fn list(service: &mut ServiceType) -> dto::AlbumRequests {
	let request = request(Method::GET, "/album_requests");
	let response = service.fetch_json::<_, dto::AlbumRequests>(&request).await;
	assert_eq!(response.status(), StatusCode::OK);
	response.into_body()
}

async fn status(service: &mut ServiceType, method: Method, endpoint: &str) -> StatusCode {
	service.fetch(&request(method, endpoint)).await.status()
}

async fn make_service(test_name: &str) -> (ServiceType, Server) {
	let server = Server::start().await;
	let mut service = ServiceType::new(test_name).await;
	service.complete_initial_setup().await;
	service.login_admin().await;
	service.index().await;
	service.login().await;
	assert!(!list(&mut service).await.is_enabled);

	// The server can only be set in the configuration file
	let config_path = format!("test-output/{test_name}/polaris.toml");
	let config = std::fs::read_to_string(&config_path).unwrap();
	let config = format!(
		"droppedneedle_url = \"{}\"\ndroppedneedle_key = \"{KEY}\"\n{config}",
		server.url
	);
	std::fs::write(config_path, config).unwrap();
	for _ in 0..100 {
		if list(&mut service).await.is_enabled {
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
	for (method, endpoint) in [
		(Method::GET, "/album_requests".to_owned()),
		(Method::PUT, format!("/album_requests/{ABSOLUTION}")),
		(Method::DELETE, format!("/album_requests/{ABSOLUTION}")),
		(Method::GET, "/catalog/search?query=khemmis".to_owned()),
		(Method::GET, format!("/catalog/album/{ABSOLUTION}")),
		(Method::GET, format!("/catalog/album/{ABSOLUTION}/cover")),
	] {
		assert_eq!(
			status(&mut service, method, &endpoint).await,
			StatusCode::UNAUTHORIZED
		);
	}
}

#[tokio::test]
async fn needs_to_be_set_up() {
	let mut service = ServiceType::new(&test_name!()).await;
	service.complete_initial_setup().await;
	service.login().await;
	assert!(!list(&mut service).await.is_enabled);
	let endpoint = "/catalog/search?query=khemmis";
	assert_eq!(
		status(&mut service, Method::GET, endpoint).await,
		StatusCode::NOT_IMPLEMENTED
	);
}

#[tokio::test]
async fn golden_path() {
	let (mut service, server) = make_service(&test_name!()).await;

	let search = request(Method::GET, "/catalog/search?query=khemmis");
	let response = service
		.fetch_json::<_, Vec<dto::CatalogAlbum>>(&search)
		.await;
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(response.body()[0].id, ABSOLUTION);

	let album = request(Method::GET, &format!("/catalog/album/{ABSOLUTION}"));
	let response = service
		.fetch_json::<_, dto::CatalogAlbumDetails>(&album)
		.await;
	assert_eq!(response.body().songs.len(), 2);

	let cover = request(Method::GET, &format!("/catalog/album/{ABSOLUTION}/cover"));
	let response = service.fetch_bytes(&cover).await;
	assert_eq!(response.status(), StatusCode::OK);
	assert_eq!(response.headers()["content-type"], "image/jpeg");

	// An album of the test collection, as if it had just been added
	let endpoint = format!("/album_requests/{HUNTED}");
	assert_eq!(
		status(&mut service, Method::PUT, &endpoint).await,
		StatusCode::OK
	);
	let requests = list(&mut service).await.requests;
	assert_eq!(requests.len(), 1);
	assert_eq!(requests[0].status, AlbumRequestStatus::Searching);
	server.update(HUNTED, json!({ "status": "imported" }));
	for _ in 0..200 {
		if list(&mut service).await.requests[0].status == AlbumRequestStatus::Available {
			break;
		}
		tokio::time::sleep(Duration::from_millis(50)).await;
	}
	let requests = list(&mut service).await.requests;
	assert_eq!(
		requests[0].collection_album.as_ref().unwrap().name,
		"Hunted"
	);

	assert_eq!(
		status(&mut service, Method::DELETE, &endpoint).await,
		StatusCode::OK
	);
	assert_eq!(
		status(&mut service, Method::DELETE, &endpoint).await,
		StatusCode::NOT_FOUND
	);
	assert!(list(&mut service).await.requests.is_empty());
}

#[tokio::test]
async fn reports_outages_without_ending_the_session() {
	let (mut service, server) = make_service(&test_name!()).await;
	for behavior in [Behavior::Unavailable, Behavior::RejectKeys] {
		server.set_behavior(behavior);
		let endpoint = format!("/album_requests/{ABSOLUTION}");
		assert_eq!(
			status(&mut service, Method::PUT, &endpoint).await,
			StatusCode::BAD_GATEWAY
		);
	}
	assert!(list(&mut service).await.requests.is_empty());
}
