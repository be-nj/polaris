use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use log::{error, info, warn};
use native_db::*;
use native_model::{native_model, Model};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::sync::Notify;
use tokio::task::spawn_blocking;

use crate::app::{auth, config, index, ndb, Error};

const REQUEST_TIMEOUT: Duration = Duration::from_secs(20);
const MAX_RESPONSE_SIZE: u64 = 1024 * 1024;

/// ListenBrainz accepts up to 1000 listens per request
const BATCH_SIZE: usize = 100;

const MIN_RETRY_DELAY: Duration = Duration::from_secs(60);
const MAX_RETRY_DELAY: Duration = Duration::from_secs(30 * 60);

/// Reports what users listen to, to a server which speaks the ListenBrainz protocol. Songs
/// are first written to the database, and only leave it once that server has accepted them.
#[derive(Clone)]
pub struct Manager {
	config_manager: config::Manager,
	index_manager: index::Manager,
	db: ndb::Manager,
	agent: ureq::Agent,
	wake: Arc<Notify>,
	/// Tokens the server refused when they were last used, by username
	rejected_tokens: Arc<Mutex<HashMap<String, String>>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Status {
	/// Host of the server listens are sent to. Listens cannot be sent anywhere without one.
	pub server: Option<String>,
	pub is_connected: bool,
	pub is_rejected: bool,
	pub num_pending: usize,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listen {
	pub virtual_path: PathBuf,
	/// When the song started playing, in seconds since the Unix epoch
	pub listened_at: i64,
}

type ListenModel = v1::ListenModel;
type ListenModelKey = v1::ListenModelKey;

#[cfg(test)]
pub mod mock;

pub mod v1 {
	use super::*;

	/// Describes the song as it was when it played: it may be gone from the collection by
	/// the time the listen is sent.
	#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
	#[native_model(id = 2, version = 1)]
	#[native_db]
	pub struct ListenModel {
		#[primary_key]
		pub id: String,
		#[secondary_key]
		pub owner: String,
		pub listened_at: i64,
		pub title: String,
		pub artists: Vec<String>,
		pub album_artists: Vec<String>,
		pub album: Option<String>,
		pub duration_seconds: Option<i64>,
	}
}

impl ListenModel {
	/// Songs without a title or an artist cannot be reported
	fn new(owner: &str, listened_at: i64, song: index::Song) -> Option<Self> {
		let artists = match song.artists.is_empty() {
			true => song.album_artists.clone(),
			false => song.artists,
		};
		if artists.is_empty() {
			return None;
		}
		let virtual_path = song.virtual_path.to_string_lossy();
		Some(Self {
			// Sorts listens by time, and makes reporting the same one twice harmless
			id: format!("{owner}\0{listened_at:020}\0{virtual_path}"),
			owner: owner.to_owned(),
			listened_at,
			title: song.title?,
			artists,
			album_artists: song.album_artists,
			album: song.album,
			duration_seconds: song.duration.filter(|d| *d > 0),
		})
	}

	fn track_metadata(&self) -> Value {
		let mut info = json!({
			"media_player": "Polaris",
			"submission_client": "Polaris",
			"submission_client_version": env!("CARGO_PKG_VERSION"),
			"artist_names": self.artists,
		});
		if let Some(duration) = self.duration_seconds {
			info["duration_ms"] = json!(duration * 1000);
		}
		if !self.album_artists.is_empty() {
			info["release_artist_name"] = json!(self.album_artists.join(", "));
		}
		let mut metadata = json!({
			"artist_name": self.artists.join(", "),
			"track_name": self.title,
			"additional_info": info,
		});
		if let Some(album) = &self.album {
			metadata["release_name"] = json!(album);
		}
		metadata
	}
}

#[derive(Debug, PartialEq, Eq)]
enum SubmissionError {
	/// The token of the user is not accepted
	Rejected,
	/// The server does not want this content, and never will
	Invalid(String),
	/// Anything which may work later
	Failed(String),
}

#[derive(Debug, PartialEq, Eq)]
enum Delivery {
	Complete,
	Incomplete,
}

impl Manager {
	pub fn new(
		config_manager: config::Manager,
		index_manager: index::Manager,
		db: ndb::Manager,
	) -> Self {
		let agent = ureq::Agent::config_builder()
			.timeout_global(Some(REQUEST_TIMEOUT))
			.http_status_as_error(false)
			// A redirect usually leads to a login page. Following it turns the request into one
			// for that page, whose success must not be mistaken for that of the submission.
			.max_redirects(0)
			.build()
			.into();
		Self {
			config_manager,
			index_manager,
			db,
			agent,
			wake: Arc::default(),
			rejected_tokens: Arc::default(),
		}
	}

	/// Sends listens as they come in, and those left from before Polaris started. Listens
	/// which could not be sent are tried again later, less and less often.
	pub fn deliver_in_background(&self) {
		let manager = self.clone();
		tokio::spawn(async move {
			let mut retry_delay = MIN_RETRY_DELAY;
			loop {
				let delay = match manager.deliver_pending().await {
					Ok(Delivery::Complete) => {
						retry_delay = MIN_RETRY_DELAY;
						None
					}
					Ok(Delivery::Incomplete) => Some(retry_delay),
					Err(e) => {
						error!("Could not process pending listens: {e}");
						Some(retry_delay)
					}
				};
				if delay.is_some() {
					retry_delay = (retry_delay * 2).min(MAX_RETRY_DELAY);
				}

				tokio::select! {
					_ = manager.wake.notified() => (),
					_ = manager.config_manager.on_config_change() => (),
					_ = tokio::time::sleep(delay.unwrap_or(MAX_RETRY_DELAY)) => (),
				}
			}
		});
	}

	pub async fn get_status(&self, username: &str) -> Result<Status, Error> {
		let token = self.config_manager.get_listenbrainz_token(username).await?;
		let url = self.config_manager.get_listenbrainz_url().await;
		let is_rejected =
			token.is_some() && self.rejected_tokens.lock().unwrap().get(username) == token.as_ref();
		Ok(Status {
			server: url
				.and_then(|u| u.parse::<http::Uri>().ok())
				.and_then(|u| u.authority().map(|a| a.to_string())),
			is_connected: token.is_some(),
			is_rejected,
			num_pending: self.count_pending(username).await?,
		})
	}

	/// Starts reporting what a user listens to, with a token they got from the server
	pub async fn connect(&self, username: &str, token: &str) -> Result<(), Error> {
		let url = self
			.config_manager
			.get_listenbrainz_url()
			.await
			.ok_or(Error::ListenbrainzNotConfigured)?;

		let token = token.trim().to_owned();
		// Anything else could not be part of a header
		if token.is_empty() || !token.chars().all(|c| c.is_ascii_graphic()) {
			return Err(Error::ListenbrainzTokenRejected);
		}

		let is_valid = spawn_blocking({
			let agent = self.agent.clone();
			let token = token.clone();
			move || validate_token(&agent, &url, &token)
		})
		.await?
		.map_err(Error::ListenbrainzUnreachable)?;
		if !is_valid {
			return Err(Error::ListenbrainzTokenRejected);
		}

		self.config_manager
			.set_listenbrainz_token(username, Some(token))
			.await?;
		self.rejected_tokens.lock().unwrap().remove(username);
		self.wake.notify_one();
		Ok(())
	}

	/// Stops reporting what a user listens to, and forgets what was not sent yet
	pub async fn disconnect(&self, username: &str) -> Result<(), Error> {
		self.config_manager
			.set_listenbrainz_token(username, None)
			.await?;
		self.rejected_tokens.lock().unwrap().remove(username);
		let pending = self.list_pending(Some(username)).await?;
		self.remove(pending).await
	}

	/// Tells the server which song a user has just started. This is of no interest later,
	/// so it is not attempted again when it fails.
	pub async fn report_playing(
		&self,
		username: &str,
		virtual_path: PathBuf,
		position: Option<Duration>,
	) -> Result<(), Error> {
		let Some((url, token)) = self.get_destination(username).await? else {
			return Ok(());
		};
		let song = self
			.index_manager
			.get_songs(vec![virtual_path])
			.await
			.remove(0)?;
		let Some(listen) = ListenModel::new(username, 0, song) else {
			return Ok(());
		};

		let mut track_metadata = listen.track_metadata();
		if let Some(position) = position {
			track_metadata["additional_info"]["progress_ms"] = json!(position.as_millis() as u64);
		}
		let document = json!({
			"listen_type": "playing_now",
			"payload": [{ "track_metadata": track_metadata }],
		});
		let agent = self.agent.clone();
		spawn_blocking(move || {
			if let Err(e) = submit(&agent, &url, &token, &document) {
				info!("Could not report the song being played: {e:?}");
			}
		});
		Ok(())
	}

	/// Records songs a user has listened to. Those which are not in the collection, or lack
	/// a title or an artist, are left out.
	pub async fn report_listens(&self, username: &str, listens: Vec<Listen>) -> Result<(), Error> {
		if self.get_destination(username).await?.is_none() {
			return Ok(());
		}

		let now = auth::now() as i64;
		let paths = listens.iter().map(|l| l.virtual_path.clone()).collect();
		let songs = self.index_manager.get_songs(paths).await;
		let models = listens
			.into_iter()
			.zip(songs)
			.filter_map(|(listen, song)| {
				ListenModel::new(username, listen.listened_at.clamp(0, now), song.ok()?)
			})
			.collect::<Vec<_>>();
		if models.is_empty() {
			return Ok(());
		}

		let db = self.db.clone();
		spawn_blocking(move || {
			let transaction = db.rw_transaction()?;
			for model in models {
				transaction.upsert(model)?;
			}
			transaction.commit()
		})
		.await?
		.map_err(|e| Error::NativeDatabase(Box::new(e)))?;

		self.wake.notify_one();
		Ok(())
	}

	async fn get_destination(&self, username: &str) -> Result<Option<(String, String)>, Error> {
		let token = self.config_manager.get_listenbrainz_token(username).await?;
		let url = self.config_manager.get_listenbrainz_url().await;
		Ok(url.zip(token))
	}

	async fn deliver_pending(&self) -> Result<Delivery, Error> {
		let Some(url) = self.config_manager.get_listenbrainz_url().await else {
			return Ok(Delivery::Complete);
		};

		let mut listens_by_owner = BTreeMap::<String, Vec<ListenModel>>::new();
		for listen in self.list_pending(None).await? {
			listens_by_owner
				.entry(listen.owner.clone())
				.or_default()
				.push(listen);
		}

		let mut delivery = Delivery::Complete;
		for (owner, listens) in listens_by_owner {
			let token = match self.config_manager.get_listenbrainz_token(&owner).await {
				Ok(Some(token)) => token,
				Ok(None) | Err(Error::UserNotFound) => {
					self.remove(listens).await?;
					continue;
				}
				Err(e) => return Err(e),
			};

			match self.deliver(&url, &token, listens).await? {
				Ok(()) => {
					self.rejected_tokens.lock().unwrap().remove(&owner);
				}
				Err(SubmissionError::Rejected) => {
					warn!("The key `{owner}` uses to report listens is no longer accepted");
					self.rejected_tokens.lock().unwrap().insert(owner, token);
					delivery = Delivery::Incomplete;
				}
				Err(SubmissionError::Invalid(e) | SubmissionError::Failed(e)) => {
					warn!("Could not report listens, trying again later: {e}");
					// This would not work for other users either
					return Ok(Delivery::Incomplete);
				}
			}
		}
		Ok(delivery)
	}

	async fn deliver(
		&self,
		url: &str,
		token: &str,
		listens: Vec<ListenModel>,
	) -> Result<Result<(), SubmissionError>, Error> {
		for batch in listens.chunks(BATCH_SIZE) {
			match self.send(url, token, batch).await? {
				Ok(()) => self.remove(batch.to_vec()).await?,
				// One bad listen has the whole batch refused: find it
				Err(SubmissionError::Invalid(_)) => {
					for listen in batch {
						match self.send(url, token, std::slice::from_ref(listen)).await? {
							Ok(()) => (),
							Err(SubmissionError::Invalid(e)) => {
								warn!("Discarding a listen of `{}`: {e}", listen.title);
							}
							Err(e) => return Ok(Err(e)),
						}
						self.remove(vec![listen.clone()]).await?;
					}
				}
				Err(e) => return Ok(Err(e)),
			}
		}
		Ok(Ok(()))
	}

	async fn send(
		&self,
		url: &str,
		token: &str,
		listens: &[ListenModel],
	) -> Result<Result<(), SubmissionError>, Error> {
		let payload = listens
			.iter()
			.map(|l| json!({ "listened_at": l.listened_at, "track_metadata": l.track_metadata() }))
			.collect::<Vec<_>>();
		let document = json!({
			"listen_type": if listens.len() == 1 { "single" } else { "import" },
			"payload": payload,
		});
		let agent = self.agent.clone();
		let (url, token) = (url.to_owned(), token.to_owned());
		Ok(spawn_blocking(move || submit(&agent, &url, &token, &document)).await?)
	}

	/// Listens which were not sent yet, from oldest to most recent for each user
	async fn list_pending(&self, owner: Option<&str>) -> Result<Vec<ListenModel>, Error> {
		let db = self.db.clone();
		let owner = owner.map(str::to_owned);
		spawn_blocking(move || {
			let transaction = db.r_transaction()?;
			let mut listens = match owner {
				Some(owner) => transaction
					.scan()
					.secondary::<ListenModel>(ListenModelKey::owner)?
					.range(owner.as_str()..=owner.as_str())?
					.collect::<Result<Vec<_>, _>>()?,
				None => transaction
					.scan()
					.primary::<ListenModel>()?
					.all()?
					.collect::<Result<Vec<_>, _>>()?,
			};
			listens.sort_by(|a, b| a.id.cmp(&b.id));
			Ok(listens)
		})
		.await?
		.map_err(|e: db_type::Error| Error::NativeDatabase(Box::new(e)))
	}

	async fn count_pending(&self, owner: &str) -> Result<usize, Error> {
		Ok(self.list_pending(Some(owner)).await?.len())
	}

	async fn remove(&self, listens: Vec<ListenModel>) -> Result<(), Error> {
		let db = self.db.clone();
		spawn_blocking(move || {
			let transaction = db.rw_transaction()?;
			for listen in listens {
				// May have been removed in the meantime, by disconnecting
				let is_pending = transaction
					.get()
					.primary::<ListenModel>(listen.id.as_str())?
					.is_some();
				if is_pending {
					transaction.remove(listen)?;
				}
			}
			transaction.commit()
		})
		.await?
		.map_err(|e| Error::NativeDatabase(Box::new(e)))
	}
}

fn read_json(response: &mut http::Response<ureq::Body>) -> Option<Value> {
	response
		.body_mut()
		.with_config()
		.limit(MAX_RESPONSE_SIZE)
		.read_to_vec()
		.ok()
		.and_then(|body| serde_json::from_slice(&body).ok())
}

fn validate_token(agent: &ureq::Agent, url: &str, token: &str) -> Result<bool, String> {
	let mut response = agent
		.get(format!("{url}/1/validate-token"))
		.header("Authorization", format!("Token {token}"))
		.call()
		.map_err(|e| e.to_string())?;
	if response.status().as_u16() == 401 {
		return Ok(false);
	}
	let status = response.status();
	read_json(&mut response)
		.and_then(|body| body["valid"].as_bool())
		.ok_or_else(|| format!("unexpected answer with status {status}"))
}

fn submit(
	agent: &ureq::Agent,
	url: &str,
	token: &str,
	document: &Value,
) -> Result<(), SubmissionError> {
	let mut response = agent
		.post(format!("{url}/1/submit-listens"))
		.header("Authorization", format!("Token {token}"))
		.header("Content-Type", "application/json")
		.send(document.to_string())
		.map_err(|e| SubmissionError::Failed(e.to_string()))?;

	let status = response.status().as_u16();
	let body = read_json(&mut response);
	match (status, body) {
		(200, Some(body)) if body["status"] == "ok" => Ok(()),
		(401, _) => Err(SubmissionError::Rejected),
		// Only trust the server itself on this, not a proxy in front of it
		(400, Some(body)) if body["error"].is_string() => {
			Err(SubmissionError::Invalid(body["error"].to_string()))
		}
		_ => Err(SubmissionError::Failed(format!(
			"unexpected answer with status {status}"
		))),
	}
}

#[cfg(test)]
mod test {
	use super::mock::{eventually, Behavior, Server, OTHER_TOKEN, TOKEN};
	use super::*;
	use crate::app::test::{Context, ContextBuilder};
	use crate::test_name;

	const ALICE: &str = "alice";
	const BOB: &str = "bob";

	struct Setup {
		ctx: Context,
		server: Server,
		db_path: PathBuf,
		manager: Manager,
	}

	async fn setup(test_name: String) -> Setup {
		let server = Server::start().await;
		let builder = ContextBuilder::new(test_name)
			.user(ALICE, "password", false)
			.user(BOB, "password", false)
			.mount("root", "test-data/small-collection");
		let db_path = builder.test_directory.join("listens");
		let ctx = builder.build().await;
		ctx.scanner.run_scan().await.unwrap();
		set_url(&ctx, Some(&server.url)).await;
		let manager = make_manager(&ctx, &db_path);
		Setup {
			ctx,
			server,
			db_path,
			manager,
		}
	}

	fn make_manager(ctx: &Context, db_path: &std::path::Path) -> Manager {
		Manager::new(
			ctx.config_manager.clone(),
			ctx.index_manager.clone(),
			ndb::Manager::new(db_path).unwrap(),
		)
	}

	async fn set_url(ctx: &Context, url: Option<&str>) {
		let mut config: config::storage::Config = ctx.config_manager.get_config().await.into();
		config.listenbrainz_url = url.map(str::to_owned);
		ctx.config_manager.apply_config(config).await.unwrap();
	}

	fn song(n: usize) -> PathBuf {
		let name = [
			"01 - Above The Water",
			"02 - Candlelight",
			"03 - Three Gates",
			"04 - Beyond The Door",
			"05 - Hunted",
		][n];
		PathBuf::from_iter(["root", "Khemmis", "Hunted", &format!("{name}.mp3")])
	}

	fn listen(n: usize, listened_at: i64) -> Listen {
		Listen {
			virtual_path: song(n),
			listened_at,
		}
	}

	fn titles(listens: &[Value]) -> Vec<&str> {
		listens
			.iter()
			.map(|l| l["track_metadata"]["track_name"].as_str().unwrap())
			.collect()
	}

	async fn num_pending(manager: &Manager, username: &str) -> usize {
		manager.get_status(username).await.unwrap().num_pending
	}

	#[tokio::test]
	async fn describes_songs() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.manager
			.report_listens(ALICE, vec![listen(0, 1_700_000_000)])
			.await
			.unwrap();
		assert_eq!(
			s.manager.deliver_pending().await.unwrap(),
			Delivery::Complete
		);

		let listens = s.server.listens(TOKEN);
		assert_eq!(listens.len(), 1);
		assert_eq!(listens[0]["listened_at"], 1_700_000_000);
		let track = &listens[0]["track_metadata"];
		assert_eq!(track["artist_name"], "Khemmis");
		assert_eq!(track["track_name"], "Above The Water");
		assert_eq!(track["release_name"], "Hunted");
		assert_eq!(track["additional_info"]["media_player"], "Polaris");
		assert_eq!(num_pending(&s.manager, ALICE).await, 0);
	}

	#[tokio::test]
	async fn keeps_listens_of_users_apart() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.manager.connect(BOB, OTHER_TOKEN).await.unwrap();
		s.manager
			.report_listens(ALICE, vec![listen(0, 1000)])
			.await
			.unwrap();
		s.manager
			.report_listens(BOB, vec![listen(1, 1000)])
			.await
			.unwrap();
		s.manager.deliver_pending().await.unwrap();
		assert_eq!(titles(&s.server.listens(TOKEN)), ["Above The Water"]);
		assert_eq!(titles(&s.server.listens(OTHER_TOKEN)), ["Candlelight"]);
	}

	#[tokio::test]
	async fn sends_nothing_for_users_who_did_not_ask() {
		let s = setup(test_name!()).await;
		s.manager
			.report_listens(ALICE, vec![listen(0, 1000)])
			.await
			.unwrap();
		s.manager
			.report_playing(ALICE, song(0), None)
			.await
			.unwrap();
		assert_eq!(num_pending(&s.manager, ALICE).await, 0);
		s.manager.deliver_pending().await.unwrap();
		assert_eq!(s.server.num_requests(), 0);
	}

	#[tokio::test]
	async fn keeps_listens_through_outages_and_restarts() {
		for behavior in [Behavior::Unavailable, Behavior::LoginPage] {
			let mut s = setup(format!("{}-{behavior:?}", test_name!())).await;
			s.manager.connect(ALICE, TOKEN).await.unwrap();
			s.server.set_behavior(behavior);
			// Not in chronological order, and one of them twice
			let listens = vec![listen(1, 2000), listen(0, 1000), listen(1, 2000)];
			s.manager.report_listens(ALICE, listens).await.unwrap();
			assert_eq!(
				s.manager.deliver_pending().await.unwrap(),
				Delivery::Incomplete
			);
			assert_eq!(num_pending(&s.manager, ALICE).await, 2);

			let db_path = s.db_path.clone();
			drop(s.manager);
			s.manager = make_manager(&s.ctx, &db_path);
			assert_eq!(num_pending(&s.manager, ALICE).await, 2);

			s.server.set_behavior(Behavior::Normal);
			s.manager.deliver_pending().await.unwrap();
			s.manager.deliver_pending().await.unwrap();
			assert_eq!(
				titles(&s.server.listens(TOKEN)),
				["Above The Water", "Candlelight"]
			);
		}
	}

	#[tokio::test]
	async fn delivers_in_the_background() {
		let s = setup(test_name!()).await;
		s.manager.deliver_in_background();
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.manager
			.report_listens(ALICE, vec![listen(0, 1000)])
			.await
			.unwrap();
		eventually(|| s.server.listens(TOKEN).len() == 1).await;
	}

	#[tokio::test]
	async fn sends_large_backlogs_in_batches() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		let count = 2 * BATCH_SIZE + 1;
		let listens = (0..count).map(|i| listen(i % 5, i as i64)).collect();
		s.manager.report_listens(ALICE, listens).await.unwrap();
		let requests_before = s.server.num_requests();
		s.manager.deliver_pending().await.unwrap();
		assert_eq!(s.server.num_requests() - requests_before, 3);
		assert_eq!(s.server.listens(TOKEN).len(), count);
	}

	#[tokio::test]
	async fn discards_only_listens_the_server_refuses() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.server.set_behavior(Behavior::RefuseTitle("Candlelight"));
		let listens = (0..3).map(|i| listen(i, 1000 + i as i64)).collect();
		s.manager.report_listens(ALICE, listens).await.unwrap();
		assert_eq!(
			s.manager.deliver_pending().await.unwrap(),
			Delivery::Complete
		);
		assert_eq!(
			titles(&s.server.listens(TOKEN)),
			["Above The Water", "Three Gates"]
		);
		assert_eq!(num_pending(&s.manager, ALICE).await, 0);
	}

	#[tokio::test]
	async fn keeps_listens_when_the_key_is_rejected() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.server.set_behavior(Behavior::RejectTokens);
		s.manager
			.report_listens(ALICE, vec![listen(0, 1000)])
			.await
			.unwrap();
		s.manager.deliver_pending().await.unwrap();
		let status = s.manager.get_status(ALICE).await.unwrap();
		assert!(status.is_connected && status.is_rejected);
		assert_eq!(status.num_pending, 1);

		// With a new key, they are sent after all
		s.server.set_behavior(Behavior::Normal);
		s.manager.connect(ALICE, OTHER_TOKEN).await.unwrap();
		assert!(!s.manager.get_status(ALICE).await.unwrap().is_rejected);
		s.manager.deliver_pending().await.unwrap();
		assert_eq!(s.server.listens(OTHER_TOKEN).len(), 1);
	}

	#[tokio::test]
	async fn verifies_keys() {
		let s = setup(test_name!()).await;
		for token in ["", "nope", "line\nbreak"] {
			assert!(matches!(
				s.manager.connect(ALICE, token).await,
				Err(Error::ListenbrainzTokenRejected)
			));
		}
		for behavior in [Behavior::Unavailable, Behavior::LoginPage] {
			s.server.set_behavior(behavior);
			assert!(matches!(
				s.manager.connect(ALICE, TOKEN).await,
				Err(Error::ListenbrainzUnreachable(_))
			));
		}
		assert!(!s.manager.get_status(ALICE).await.unwrap().is_connected);

		set_url(&s.ctx, None).await;
		assert!(matches!(
			s.manager.connect(ALICE, TOKEN).await,
			Err(Error::ListenbrainzNotConfigured)
		));
	}

	#[tokio::test]
	async fn forgets_users_who_disconnect_or_are_deleted() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.manager.connect(BOB, OTHER_TOKEN).await.unwrap();
		s.server.set_behavior(Behavior::Unavailable);
		for user in [ALICE, BOB] {
			s.manager
				.report_listens(user, vec![listen(0, 1000)])
				.await
				.unwrap();
		}

		s.manager.disconnect(ALICE).await.unwrap();
		assert_eq!(num_pending(&s.manager, ALICE).await, 0);
		assert_eq!(num_pending(&s.manager, BOB).await, 1);

		s.ctx.config_manager.delete_user(BOB).await.unwrap();
		s.manager.deliver_pending().await.unwrap();
		assert!(s.manager.list_pending(None).await.unwrap().is_empty());
	}

	#[tokio::test]
	async fn reports_the_song_being_played() {
		let s = setup(test_name!()).await;
		s.manager.connect(ALICE, TOKEN).await.unwrap();
		s.manager
			.report_playing(ALICE, song(4), Some(Duration::from_secs(42)))
			.await
			.unwrap();
		eventually(|| s.server.now_playing(TOKEN).len() == 1).await;
		let playing = &s.server.now_playing(TOKEN)[0];
		assert!(playing.get("listened_at").is_none());
		let track = &playing["track_metadata"];
		assert_eq!(track["track_name"], "Hunted");
		assert_eq!(track["additional_info"]["progress_ms"], 42000);
		assert!(s.server.listens(TOKEN).is_empty());
	}
}
