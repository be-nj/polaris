use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{info, warn};
use native_db::*;
use native_model::{native_model, Model};
use serde::{Deserialize, Serialize};
use tokio::sync::Notify;
use tokio::task::spawn_blocking;

use crate::app::{artist_image::simplify_name, auth, config, index, ndb, scanner, Error};

mod client;
#[cfg(test)]
pub mod mock;

use client::{Client, RequestState};

const POLL_INTERVAL: Duration = Duration::from_secs(3);
const RETRY_DELAY: Duration = Duration::from_secs(30);

/// DroppedNeedle may take a moment to list a request it has just accepted
const MISSING_REQUEST_GRACE: i64 = 60;

/// How long downloaded albums are expected to take to show up in the collection. Those
/// which still have not after that are most likely there under another name.
const SCAN_GRACE: i64 = 10 * 60;

const MAX_SEARCH_RESULTS: usize = 40;
const MIN_SEARCH_SCORE: i64 = 65;

/// Lets users look for albums which are not in the collection, and have DroppedNeedle
/// download them into it. DroppedNeedle sees all requests as coming from the owner of its
/// key, so this keeps track of who made them.
#[derive(Clone)]
pub struct Manager {
	config_manager: config::Manager,
	index_manager: index::Manager,
	scanner: scanner::Scanner,
	db: ndb::Manager,
	client: Client,
	wake: Arc<Notify>,
	/// Latest known state of unfinished requests, by album ID
	progress: Arc<Mutex<HashMap<String, Progress>>>,
}

/// An album of the catalog, which is MusicBrainz
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CatalogAlbum {
	pub id: String,
	pub title: String,
	pub artist: String,
	pub year: Option<i64>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogAlbumDetails {
	pub album: CatalogAlbum,
	pub songs: Vec<CatalogSong>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CatalogSong {
	pub disc_number: i64,
	pub track_number: i64,
	pub title: String,
	pub duration_seconds: Option<i64>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Status {
	Searching,
	Waiting,
	/// Someone has to make a decision in DroppedNeedle
	NeedsReview,
	Downloading,
	/// Downloaded, and being added to the collection
	Adding,
	Available,
	/// In the collection, but without some of its songs
	Incomplete,
	Failed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Request {
	pub album: CatalogAlbum,
	pub requested_at: i64,
	pub status: Status,
	pub progress_percent: Option<u8>,
	/// Seconds until the download is expected to complete
	pub remaining_seconds: Option<i64>,
	/// What went wrong, in the words of DroppedNeedle
	pub error: Option<String>,
	/// Album of the collection this request led to
	pub collection_album: Option<index::AlbumHeader>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Progress {
	status: Status,
	percent: Option<u8>,
	completes_at: Option<i64>,
}

type RequestModel = v1::RequestModel;
type RequestModelKey = v1::RequestModelKey;
type Outcome = v1::Outcome;

pub mod v1 {
	use super::*;

	#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
	pub enum Outcome {
		#[default]
		Unfinished,
		Complete,
		Incomplete,
		Failed,
	}

	#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
	#[native_model(id = 3, version = 1)]
	#[native_db]
	pub struct RequestModel {
		#[primary_key]
		pub id: String,
		#[secondary_key]
		pub owner: String,
		pub album_id: String,
		pub title: String,
		pub artist: String,
		pub year: Option<i64>,
		pub requested_at: i64,
		pub finished_at: Option<i64>,
		pub outcome: Outcome,
		pub error: Option<String>,
	}
}

impl RequestModel {
	fn make_id(owner: &str, album_id: &str) -> String {
		format!("{owner}\0{album_id}")
	}

	fn new(owner: &str, album: CatalogAlbum) -> Self {
		Self {
			id: Self::make_id(owner, &album.id),
			owner: owner.to_owned(),
			album_id: album.id,
			title: album.title,
			artist: album.artist,
			year: album.year,
			requested_at: auth::now() as i64,
			..Default::default()
		}
	}

	fn is_unfinished(&self) -> bool {
		self.outcome == Outcome::Unfinished
	}

	fn finish(&mut self, outcome: Outcome, error: Option<String>) {
		self.outcome = outcome;
		self.error = error;
		self.finished_at = Some(auth::now() as i64);
	}
}

impl Manager {
	pub fn new(
		config_manager: config::Manager,
		index_manager: index::Manager,
		scanner: scanner::Scanner,
		db: ndb::Manager,
	) -> Self {
		Self {
			client: Client::new(config_manager.clone()),
			config_manager,
			index_manager,
			scanner,
			db,
			wake: Arc::default(),
			progress: Arc::default(),
		}
	}

	/// Follows requests until DroppedNeedle is done with them, including those made before
	/// Polaris was last restarted.
	pub fn follow_in_background(&self) {
		let manager = self.clone();
		tokio::spawn(async move {
			let mut is_failing = false;
			loop {
				let delay = match manager.update_unfinished().await {
					Ok(num_unfinished) => {
						is_failing = false;
						(num_unfinished > 0).then_some(POLL_INTERVAL)
					}
					Err(e) => {
						if !is_failing {
							warn!("Could not follow album requests: {e}");
						}
						is_failing = true;
						Some(RETRY_DELAY)
					}
				};
				tokio::select! {
					_ = manager.wake.notified() => (),
					_ = manager.config_manager.on_config_change() => (),
					_ = async {
						match delay {
							Some(delay) => tokio::time::sleep(delay).await,
							None => std::future::pending().await,
						}
					} => (),
				}
			}
		});
	}

	pub async fn is_enabled(&self) -> bool {
		self.config_manager.get_droppedneedle().await.is_some()
	}

	/// Finds albums which are not in the collection. Looking for an artist by name returns
	/// all of their albums.
	pub async fn search(&self, query: &str) -> Result<Vec<CatalogAlbum>, Error> {
		let results = self.client.search(query.trim()).await?;

		let simple_query = simplify_name(query);
		let artist = results
			.artists
			.into_iter()
			.find(|a| simplify_name(&a.name) == simple_query);
		let mut albums = match &artist {
			Some(artist) => self.client.get_artist_albums(artist).await?,
			None => vec![],
		};
		// Leave some room for albums by others
		albums.truncate(MAX_SEARCH_RESULTS * 3 / 4);
		for (album, score) in results.albums {
			// Next to the albums of an artist, only those named after them are of interest
			let is_relevant = match artist {
				Some(_) => simplify_name(&album.title) == simple_query,
				None => score >= MIN_SEARCH_SCORE,
			};
			if is_relevant && !albums.iter().any(|a| a.id == album.id) {
				albums.push(album);
			}
		}

		let collection = self.index_manager.get_albums().await;
		albums.retain(|a| find_in_collection(&collection, a).is_none());
		albums.truncate(MAX_SEARCH_RESULTS);
		Ok(albums)
	}

	pub async fn get_album(&self, album_id: &str) -> Result<CatalogAlbumDetails, Error> {
		let (album, songs) = tokio::try_join!(
			self.client.get_album(album_id),
			self.client.get_songs(album_id)
		)?;
		Ok(CatalogAlbumDetails { album, songs })
	}

	/// Returns the bytes of a JPEG, PNG or WebP image, along with its content type
	pub async fn get_cover(&self, album_id: &str) -> Result<(Vec<u8>, &'static str), Error> {
		self.client.get_cover(album_id).await
	}

	/// Requests of a user, most recent first
	pub async fn list(&self, username: &str) -> Result<Vec<Request>, Error> {
		let mut models = self.read_models(Some(username)).await?;
		models.sort_by(|a, b| (b.requested_at, &b.id).cmp(&(a.requested_at, &a.id)));
		let collection = match models.iter().all(|m| m.is_unfinished()) {
			true => vec![],
			false => self.index_manager.get_albums().await,
		};
		let progress = self.progress.lock().unwrap().clone();
		let now = auth::now() as i64;
		Ok(models
			.into_iter()
			.map(|m| describe(m, &progress, &collection, now))
			.collect())
	}

	/// Asks for an album. Asking again for one which could not be found starts over.
	pub async fn request(&self, username: &str, album_id: &str) -> Result<(), Error> {
		let id = RequestModel::make_id(username, album_id);
		let is_pending = self
			.read_models(Some(username))
			.await?
			.iter()
			.any(|m| m.id == id && m.is_unfinished());
		if is_pending {
			return Ok(());
		}

		let album = self.client.get_album(album_id).await?;
		self.client.request(&album).await?;
		info!(
			"`{username}` requested `{}` by `{}`",
			album.title, album.artist
		);
		self.progress.lock().unwrap().remove(album_id);
		self.write_models(vec![RequestModel::new(username, album)])
			.await?;
		self.wake.notify_one();
		Ok(())
	}

	/// Forgets a request, and stops the download unless someone else is waiting for it
	pub async fn remove(&self, username: &str, album_id: &str) -> Result<(), Error> {
		let id = RequestModel::make_id(username, album_id);
		let (mut own, others): (Vec<_>, Vec<_>) = self
			.read_models(None)
			.await?
			.into_iter()
			.filter(|m| m.album_id == album_id)
			.partition(|m| m.id == id);
		let Some(model) = own.pop() else {
			return Err(Error::AlbumRequestNotFound);
		};
		if model.is_unfinished() && !others.iter().any(|m| m.is_unfinished()) {
			self.client.cancel(album_id).await?;
			self.progress.lock().unwrap().remove(album_id);
		}

		let db = self.db.clone();
		spawn_blocking(move || {
			let transaction = db.rw_transaction()?;
			let current = transaction.get().primary::<RequestModel>(id)?;
			if let Some(current) = current {
				transaction.remove(current)?;
			}
			transaction.commit()
		})
		.await?
		.map_err(|e| Error::NativeDatabase(Box::new(e)))
	}

	/// Returns how many requests are still unfinished
	async fn update_unfinished(&self) -> Result<usize, Error> {
		if !self.is_enabled().await {
			return Ok(0);
		}
		// Read before asking DroppedNeedle, which already knows about all of these
		let models = self.read_unfinished().await?;
		if models.is_empty() {
			return Ok(0);
		}

		let mut states = self.client.get_active_requests().await?;
		if models.iter().any(|m| !states.contains_key(&m.album_id)) {
			for (album_id, state) in self.client.get_finished_requests().await? {
				states.entry(album_id).or_insert(state);
			}
		}

		let now = auth::now() as i64;
		let mut num_unfinished = 0;
		let mut finished = vec![];
		let mut progress = HashMap::new();
		for mut model in models {
			match states.get(&model.album_id) {
				Some(RequestState::Active(p)) => {
					progress.insert(model.album_id, *p);
					num_unfinished += 1;
				}
				Some(RequestState::Finished(outcome, error)) => {
					model.finish(*outcome, error.clone());
					finished.push(model);
				}
				None if now - model.requested_at < MISSING_REQUEST_GRACE => num_unfinished += 1,
				None => {
					model.finish(Outcome::Failed, None);
					finished.push(model);
				}
			}
		}
		*self.progress.lock().unwrap() = progress;

		if !finished.is_empty() {
			let has_new_files = finished.iter().any(|m| m.outcome != Outcome::Failed);
			self.update_models(finished).await?;
			if has_new_files {
				self.scanner.queue_scan();
			}
		}
		Ok(num_unfinished)
	}

	async fn read_unfinished(&self) -> Result<Vec<RequestModel>, Error> {
		let mut models = self.read_models(None).await?;
		models.retain(|m| m.is_unfinished());
		Ok(models)
	}

	async fn read_models(&self, owner: Option<&str>) -> Result<Vec<RequestModel>, Error> {
		let db = self.db.clone();
		let owner = owner.map(str::to_owned);
		spawn_blocking(move || {
			let transaction = db.r_transaction()?;
			match owner {
				Some(owner) => transaction
					.scan()
					.secondary::<RequestModel>(RequestModelKey::owner)?
					.range(owner.as_str()..=owner.as_str())?
					.collect::<Result<Vec<_>, _>>(),
				None => transaction
					.scan()
					.primary::<RequestModel>()?
					.all()?
					.collect::<Result<Vec<_>, _>>(),
			}
		})
		.await?
		.map_err(|e: db_type::Error| Error::NativeDatabase(Box::new(e)))
	}

	async fn write_models(&self, models: Vec<RequestModel>) -> Result<(), Error> {
		let db = self.db.clone();
		spawn_blocking(move || {
			let transaction = db.rw_transaction()?;
			for model in models {
				transaction.upsert(model)?;
			}
			transaction.commit()
		})
		.await?
		.map_err(|e| Error::NativeDatabase(Box::new(e)))
	}

	/// Leaves out requests which were removed or made again in the meantime
	async fn update_models(&self, models: Vec<RequestModel>) -> Result<(), Error> {
		let db = self.db.clone();
		spawn_blocking(move || {
			let transaction = db.rw_transaction()?;
			for model in models {
				let current = transaction
					.get()
					.primary::<RequestModel>(model.id.as_str())?;
				if current
					.is_some_and(|c| c.is_unfinished() && c.requested_at == model.requested_at)
				{
					transaction.upsert(model)?;
				}
			}
			transaction.commit()
		})
		.await?
		.map_err(|e| Error::NativeDatabase(Box::new(e)))
	}
}

fn describe(
	model: RequestModel,
	progress: &HashMap<String, Progress>,
	collection: &[index::AlbumHeader],
	now: i64,
) -> Request {
	let progress = progress
		.get(&model.album_id)
		.filter(|_| model.is_unfinished());
	let album = CatalogAlbum {
		id: model.album_id,
		title: model.title,
		artist: model.artist,
		year: model.year,
	};
	let collection_album = match model.outcome {
		Outcome::Unfinished => None,
		_ => find_in_collection(collection, &album).cloned(),
	};
	let is_recent = model.finished_at.is_some_and(|t| now - t < SCAN_GRACE);
	let status = match (model.outcome, &collection_album) {
		(Outcome::Unfinished, _) => progress.map_or(Status::Searching, |p| p.status),
		(Outcome::Incomplete, _) => Status::Incomplete,
		// DroppedNeedle keeps looking for albums it could not find
		(_, Some(_)) => Status::Available,
		(Outcome::Complete, None) if is_recent => Status::Adding,
		(Outcome::Complete, None) => Status::Available,
		(Outcome::Failed, None) => Status::Failed,
	};
	Request {
		album,
		requested_at: model.requested_at,
		status,
		progress_percent: progress.and_then(|p| p.percent),
		remaining_seconds: progress
			.and_then(|p| p.completes_at)
			.map(|t| (t - now).max(0)),
		error: model.error.filter(|_| status == Status::Failed),
		collection_album,
	}
}

fn find_in_collection<'a>(
	collection: &'a [index::AlbumHeader],
	album: &CatalogAlbum,
) -> Option<&'a index::AlbumHeader> {
	let artist = simplify_name(&album.artist);
	let title = simplify_name(&album.title);
	let base_title = simplify_name(strip_edition(&album.title));
	let mut candidates = collection.iter().filter(|a| {
		a.artists.iter().any(|a| simplify_name(a) == artist)
			|| simplify_name(&a.artists.join(" ")) == artist
	});
	candidates
		.clone()
		.find(|a| simplify_name(&a.name) == title)
		.or_else(|| candidates.find(|a| simplify_name(strip_edition(&a.name)) == base_title))
}

/// Removes the likes of `(Deluxe Edition)` from the end of the title of an album
fn strip_edition(title: &str) -> &str {
	const WORDS: [&str; 7] = [
		"anniversary",
		"bonus",
		"deluxe",
		"edition",
		"expanded",
		"remaster",
		"version",
	];
	let trimmed = title.trim_end();
	let Some(start) = trimmed.rfind(['(', '[']) else {
		return title;
	};
	let suffix = trimmed[start..].to_lowercase();
	let is_edition = suffix.ends_with([')', ']']) && WORDS.iter().any(|w| suffix.contains(w));
	match is_edition && start > 0 {
		true => strip_edition(&trimmed[..start]),
		false => title,
	}
}

#[cfg(test)]
mod test {
	use serde_json::json;

	use super::mock::{Behavior, Server, ABSOLUTION, DESOLATION, HUNTED, KEY, ROMANCE};
	use super::*;
	use crate::app::test::{Context, ContextBuilder};
	use crate::test_name;

	const ALICE: &str = "alice";
	const BOB: &str = "bob";

	struct Setup {
		ctx: Context,
		server: Server,
		manager: Manager,
		db: ndb::Manager,
	}

	impl Setup {
		async fn only_request(&self, username: &str) -> Request {
			let mut requests = self.manager.list(username).await.unwrap();
			assert_eq!(requests.len(), 1);
			requests.remove(0)
		}

		/// Makes it look like everything happened earlier
		async fn age(&self, seconds: i64) {
			let mut models = self.manager.read_models(None).await.unwrap();
			for model in &mut models {
				model.requested_at -= seconds;
				model.finished_at = model.finished_at.map(|t| t - seconds);
			}
			self.manager.write_models(models).await.unwrap();
		}
	}

	async fn setup(test_name: String) -> Setup {
		let server = Server::start().await;
		let builder = ContextBuilder::new(test_name)
			.user(ALICE, "password", false)
			.user(BOB, "password", false)
			.mount("root", "test-data/small-collection");
		let db_path = builder.test_directory.join("requests");
		let ctx = builder.build().await;
		ctx.scanner.run_scan().await.unwrap();
		let mut config: config::storage::Config = ctx.config_manager.get_config().await.into();
		config.droppedneedle_url = Some(format!("{}/", server.url));
		config.droppedneedle_key = Some(KEY.to_owned());
		ctx.config_manager.apply_config(config).await.unwrap();
		let db = ndb::Manager::new(&db_path).unwrap();
		let manager = make_manager(&ctx, &db);
		Setup {
			ctx,
			server,
			manager,
			db,
		}
	}

	fn make_manager(ctx: &Context, db: &ndb::Manager) -> Manager {
		Manager::new(
			ctx.config_manager.clone(),
			ctx.index_manager.clone(),
			ctx.scanner.clone(),
			db.clone(),
		)
	}

	fn ids(albums: &[CatalogAlbum]) -> Vec<&str> {
		albums.iter().map(|a| a.id.as_str()).collect()
	}

	#[tokio::test]
	async fn searching_for_an_artist_finds_their_missing_albums() {
		let s = setup(test_name!()).await;
		let albums = s.manager.search(" khemmis").await.unwrap();
		assert_eq!(ids(&albums), [ABSOLUTION, DESOLATION]);
		assert_eq!(albums[0].artist, "KHEMMIS");
		assert_eq!(albums[0].year, Some(2015));
	}

	#[tokio::test]
	async fn searching_for_an_album_finds_good_matches() {
		let s = setup(test_name!()).await;
		let albums = s.manager.search("romance").await.unwrap();
		assert_eq!(ids(&albums), [ROMANCE]);
		let albums = s.manager.search("khemmis hunted").await.unwrap();
		assert!(albums.is_empty());
	}

	#[tokio::test]
	async fn describes_albums() {
		let s = setup(test_name!()).await;
		let details = s.manager.get_album(ABSOLUTION).await.unwrap();
		assert_eq!(details.album.title, "Absolution");
		assert_eq!(details.songs.len(), 2);
		assert_eq!(details.songs[0].duration_seconds, Some(421));
		assert_eq!(details.songs[1].duration_seconds, None);
	}

	#[tokio::test]
	async fn only_returns_covers_which_are_images() {
		let s = setup(test_name!()).await;
		let (_, content_type) = s.manager.get_cover(ABSOLUTION).await.unwrap();
		assert_eq!(content_type, "image/jpeg");
		for id in [DESOLATION, ROMANCE] {
			assert!(matches!(
				s.manager.get_cover(id).await,
				Err(Error::CatalogCoverNotFound)
			));
		}
	}

	#[tokio::test]
	async fn refuses_ids_which_lead_elsewhere() {
		let s = setup(test_name!()).await;
		for id in ["", "../../settings", &format!("{ABSOLUTION}/../x")] {
			assert!(matches!(
				s.manager.request(ALICE, id).await,
				Err(Error::CatalogAlbumNotFound)
			));
			assert!(matches!(
				s.manager.get_cover(id).await,
				Err(Error::CatalogAlbumNotFound)
			));
		}
	}

	#[tokio::test]
	async fn follows_a_request_until_it_is_in_the_collection() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, HUNTED).await.unwrap();
		assert_eq!(s.only_request(ALICE).await.status, Status::Searching);
		assert!(s.manager.list(BOB).await.unwrap().is_empty());

		let fields = json!({ "waiting_reason": "no_download_source" });
		s.server.update(HUNTED, fields);
		assert_eq!(s.manager.update_unfinished().await.unwrap(), 1);
		assert_eq!(s.only_request(ALICE).await.status, Status::Waiting);

		let eta = auth::now() as i64 + 100;
		s.server.update(
			HUNTED,
			json!({
				"waiting_reason": null,
				"status": "downloading",
				"task_state": "downloading",
				"progress": 42.0,
				"eta": eta,
			}),
		);
		s.manager.update_unfinished().await.unwrap();
		let request = s.only_request(ALICE).await;
		assert_eq!(request.status, Status::Downloading);
		assert_eq!(request.progress_percent, Some(42));
		assert!((90..=100).contains(&request.remaining_seconds.unwrap()));
		assert_eq!(request.collection_album, None);

		let fields = json!({ "task_state": "awaiting_review" });
		s.server.update(HUNTED, fields);
		s.manager.update_unfinished().await.unwrap();
		let request = s.only_request(ALICE).await;
		assert_eq!(request.status, Status::NeedsReview);
		assert_eq!(request.progress_percent, None);

		s.server.update(HUNTED, json!({ "status": "imported" }));
		assert_eq!(s.manager.update_unfinished().await.unwrap(), 0);
		let request = s.only_request(ALICE).await;
		assert_eq!(request.status, Status::Available);
		assert_eq!(request.collection_album.unwrap().name, "Hunted");
	}

	#[tokio::test]
	async fn waits_for_the_scan_to_find_a_downloaded_album() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, ABSOLUTION).await.unwrap();
		s.server.update(ABSOLUTION, json!({ "status": "imported" }));
		s.manager.update_unfinished().await.unwrap();
		assert_eq!(s.only_request(ALICE).await.status, Status::Adding);

		// It may be in the collection under another name
		s.age(SCAN_GRACE).await;
		let request = s.only_request(ALICE).await;
		assert_eq!(request.status, Status::Available);
		assert_eq!(request.collection_album, None);
	}

	#[tokio::test]
	async fn failed_requests_can_be_made_again() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, ABSOLUTION).await.unwrap();
		s.manager.request(ALICE, ABSOLUTION).await.unwrap();
		assert_eq!(s.server.num_accepted(), 1);

		let fields = json!({ "status": "failed", "error_message": "Not a good match" });
		s.server.update(ABSOLUTION, fields);
		s.manager.update_unfinished().await.unwrap();
		let request = s.only_request(ALICE).await;
		assert_eq!(request.status, Status::Failed);
		assert_eq!(request.error.as_deref(), Some("Not a good match"));

		s.manager.request(ALICE, ABSOLUTION).await.unwrap();
		assert_eq!(s.server.num_accepted(), 2);
		let request = s.only_request(ALICE).await;
		assert_eq!(request.status, Status::Searching);
		assert_eq!(request.error, None);
	}

	#[tokio::test]
	async fn keeps_downloading_for_other_users() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, ABSOLUTION).await.unwrap();
		s.manager.request(BOB, ABSOLUTION).await.unwrap();

		s.manager.remove(ALICE, ABSOLUTION).await.unwrap();
		assert!(s.manager.list(ALICE).await.unwrap().is_empty());
		assert_eq!(s.server.status(ABSOLUTION).unwrap(), "pending");

		s.manager.remove(BOB, ABSOLUTION).await.unwrap();
		assert_eq!(s.server.status(ABSOLUTION).unwrap(), "cancelled");
		assert!(matches!(
			s.manager.remove(BOB, ABSOLUTION).await,
			Err(Error::AlbumRequestNotFound)
		));
	}

	#[tokio::test]
	async fn removing_a_finished_request_cancels_nothing() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, HUNTED).await.unwrap();
		s.server.update(HUNTED, json!({ "status": "imported" }));
		s.manager.update_unfinished().await.unwrap();
		s.server.set_behavior(Behavior::Unavailable);
		s.manager.remove(ALICE, HUNTED).await.unwrap();
		assert!(s.manager.list(ALICE).await.unwrap().is_empty());
	}

	#[tokio::test]
	async fn keeps_requests_through_outages_and_restarts() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, HUNTED).await.unwrap();
		for behavior in [
			Behavior::Unavailable,
			Behavior::LoginPage,
			Behavior::RejectKeys,
		] {
			s.server.set_behavior(behavior);
			s.age(MISSING_REQUEST_GRACE).await;
			assert!(s.manager.update_unfinished().await.is_err());
			assert!(s.manager.search("khemmis").await.is_err());
			assert!(s.manager.request(ALICE, DESOLATION).await.is_err());
			assert!(s.manager.remove(ALICE, HUNTED).await.is_err());
			assert_eq!(s.only_request(ALICE).await.status, Status::Searching);
		}

		s.server.set_behavior(Behavior::Normal);
		s.server.update(HUNTED, json!({ "status": "imported" }));
		let manager = make_manager(&s.ctx, &s.db);
		manager.follow_in_background();
		for _ in 0..200 {
			if s.only_request(ALICE).await.status == Status::Available {
				return;
			}
			tokio::time::sleep(Duration::from_millis(25)).await;
		}
		panic!("The request was not followed");
	}

	#[tokio::test]
	async fn gives_up_on_requests_droppedneedle_does_not_know() {
		let s = setup(test_name!()).await;
		s.manager.request(ALICE, ABSOLUTION).await.unwrap();
		s.server.forget(ABSOLUTION);
		assert_eq!(s.manager.update_unfinished().await.unwrap(), 1);
		s.age(MISSING_REQUEST_GRACE).await;
		assert_eq!(s.manager.update_unfinished().await.unwrap(), 0);
		assert_eq!(s.only_request(ALICE).await.status, Status::Failed);
	}

	#[test]
	fn recognizes_albums_of_the_collection() {
		let header = |artists: &[&str], name: &str| index::AlbumHeader {
			name: name.to_owned(),
			artists: artists.iter().map(|a| a.to_string()).collect(),
			..Default::default()
		};
		let collection = [
			header(&["Kings Of Leon"], "Only by the Night (Deluxe Edition)"),
			header(&["Simon", "Garfunkel"], "Bookends"),
			header(&["Sigur Rós"], "( )"),
			header(&["Weezer"], "Weezer (Blue Album)"),
		];
		let find = |artist: &str, title: &str| {
			let album = CatalogAlbum {
				artist: artist.to_owned(),
				title: title.to_owned(),
				..Default::default()
			};
			find_in_collection(&collection, &album).map(|a| a.name.as_str())
		};
		assert_eq!(
			find("Kings of Leon", "Only By The Night"),
			Some("Only by the Night (Deluxe Edition)")
		);
		assert_eq!(find("Simon", "Bookends [2001 Remaster]"), Some("Bookends"));
		assert_eq!(find("Sigur Rós", "( )"), Some("( )"));
		assert_eq!(find("Kings of Leon", "WALLS"), None);
		assert_eq!(find("Someone Else", "Bookends"), None);
		assert_eq!(find("Weezer", "Weezer"), None);
	}
}
