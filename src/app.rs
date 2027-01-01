use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use rand::rngs::OsRng;
use rand::RngCore;

use crate::paths::Paths;

pub mod album_request;
pub mod artist_image;
pub mod auth;
pub mod config;
pub mod ddns;
pub mod formats;
pub mod index;
pub mod loudness;
pub mod ndb;
pub mod oidc;
pub mod peaks;
pub mod playlist;
pub mod scanner;
pub mod scrobble;
pub mod thumbnail;
pub mod transcode;

#[cfg(test)]
pub mod test;

#[derive(thiserror::Error, Debug)]
pub enum Error {
	#[error(transparent)]
	ThreadPoolBuilder(#[from] rayon::ThreadPoolBuildError),
	#[error(transparent)]
	ThreadJoining(#[from] tokio::task::JoinError),

	#[error("Filesystem error for `{0}`: `{1}`")]
	Io(PathBuf, std::io::Error),
	#[error(transparent)]
	FileWatch(#[from] notify::Error),
	#[error(transparent)]
	Ape(#[from] ape::Error),
	#[error("ID3 error in `{0}`: `{1}`")]
	Id3(PathBuf, id3::Error),
	#[error("Metaflac error in `{0}`: `{1}`")]
	Metaflac(PathBuf, metaflac::Error),
	#[error("Mp4aMeta error in `{0}`: `{1}`")]
	Mp4aMeta(PathBuf, mp4ameta::Error),
	#[error(transparent)]
	Opus(#[from] opus_headers::ParseError),
	#[error(transparent)]
	Vorbis(#[from] lewton::VorbisError),
	#[error("Could not find a Vorbis comment within flac file")]
	VorbisCommentNotFoundInFlacFile,
	#[error("Could not read thumbnail image in `{0}`:\n\n{1}")]
	Image(PathBuf, image::error::ImageError),
	#[error("This file format is not supported: {0}")]
	UnsupportedFormat(&'static str),

	#[error("Audio transcoding requires ffmpeg, which could not be found on this system")]
	TranscodingUnavailable,
	#[error("Could not transcode audio file: {0}")]
	Transcoding(PathBuf),

	#[error("Could not measure the loudness of audio file: {0}")]
	LoudnessMeasurement(PathBuf),
	#[error(transparent)]
	LoudnessSerialization(bitcode::Error),

	#[error("No tracks found in audio file: {0}")]
	MediaEmpty(PathBuf),
	#[error(transparent)]
	MediaDecode(symphonia::core::errors::Error),
	#[error(transparent)]
	MediaDecoder(symphonia::core::errors::Error),
	#[error(transparent)]
	MediaPacket(symphonia::core::errors::Error),
	#[error(transparent)]
	MediaProbe(symphonia::core::errors::Error),

	#[error(transparent)]
	PeaksSerialization(bitcode::Error),
	#[error(transparent)]
	PeaksDeserialization(bitcode::Error),

	#[error(transparent)]
	NativeDatabase(#[from] Box<native_db::db_type::Error>),
	#[error("Could not initialize database")]
	NativeDatabaseCreation(Box<native_db::db_type::Error>),

	#[error("DDNS update query failed with HTTP status code `{0}`")]
	DDNSUpdateRejected(u16),
	#[error("DDNS update query failed to complete: `{0}`")]
	DDNSUpdate(String),

	#[error("Auth secret does not have the expected format")]
	AuthenticationSecretInvalid,
	#[error("Missing auth secret")]
	AuthenticationSecretNotFound,
	#[error("Missing settings")]
	MiscSettingsNotFound,
	#[error("Index album art pattern is not a valid regex")]
	IndexAlbumArtPatternInvalid,
	#[error("Scan exclude pattern is not a valid regex")]
	ScanExcludePatternInvalid,
	#[error("DDNS update URL is invalid")]
	DDNSUpdateURLInvalid,
	#[error("Configuration of OpenID Connect provider `{0}` is invalid: {1}")]
	OidcProviderInvalid(String, String),
	#[error("Unknown OpenID Connect provider")]
	OidcProviderNotFound,
	#[error("Could not communicate with OpenID Connect provider: {0}")]
	OidcProviderUnreachable(String),
	#[error("OpenID Connect provider returned an invalid response: {0}")]
	OidcInvalidResponse(String),
	#[error("This sign-in attempt has expired or was already completed")]
	OidcLoginExpired,
	#[error("The code challenge is not a base64url-encoded SHA-256 hash")]
	OidcInvalidCodeChallenge,
	#[error("User `{0}` is not allowed to sign in")]
	OidcAccessDenied(String),
	#[error("User `{0}` already exists and was not created through this single sign-on provider. Set `link_existing_users = true` for the provider to link them, or add the identity to the `oidc_identities` of the user in the configuration file.")]
	OidcAccountNotLinked(String),
	#[error("Single sign-on requires `public_url` to be set in the configuration file")]
	OidcPublicUrlMissing,

	#[error("The address of the ListenBrainz server is invalid")]
	ListenbrainzUrlInvalid,
	#[error("No ListenBrainz server is configured")]
	ListenbrainzNotConfigured,
	#[error("The ListenBrainz server does not know this key")]
	ListenbrainzTokenRejected,
	#[error("Could not communicate with the ListenBrainz server: {0}")]
	ListenbrainzUnreachable(String),

	#[error("The address of DroppedNeedle is invalid")]
	DroppedneedleUrlInvalid,
	#[error("DroppedNeedle is not configured")]
	DroppedneedleNotConfigured,
	#[error("DroppedNeedle does not accept the key in the configuration")]
	DroppedneedleKeyRejected,
	#[error("Could not communicate with DroppedNeedle: {0}")]
	DroppedneedleUnreachable(String),
	#[error("This album is not in the catalog")]
	CatalogAlbumNotFound,
	#[error("The catalog has no cover for this album")]
	CatalogCoverNotFound,
	#[error("This album was not requested")]
	AlbumRequestNotFound,

	#[error("Could not deserialize configuration: `{0}`")]
	ConfigDeserialization(toml::de::Error),
	#[error("Could not serialize configuration: `{0}`")]
	ConfigSerialization(toml::ser::Error),
	#[error("Could not deserialize collection")]
	IndexDeserialization,
	#[error("Could not serialize collection")]
	IndexSerialization,

	#[error("Invalid Directory")]
	InvalidDirectory(String),
	#[error("The following virtual path is invalid: `{0}`")]
	InvalidVirtualPath(PathBuf),
	#[error("The following virtual path could not be mapped to a real path: `{0}`")]
	VirtualPathNotMounted(PathBuf),
	#[error("The following real path could not be mapped to a virtual path: `{0}`")]
	RealPathNotMounted(PathBuf),
	#[error("User not found")]
	UserNotFound,
	#[error("Directory not found: {0}")]
	DirectoryNotFound(PathBuf),
	#[error("Artist not found")]
	ArtistNotFound,
	#[error("No picture is available for this artist")]
	ArtistImageNotFound,
	#[error("Could not look up a picture for artist `{0}`: {1}")]
	ArtistImageLookup(String, String),
	#[error("Album not found")]
	AlbumNotFound,
	#[error("Genre not found")]
	GenreNotFound,
	#[error("Song not found")]
	SongNotFound,
	#[error("Invalid search query syntax")]
	SearchQueryParse,
	#[error("Playlist not found")]
	PlaylistNotFound,
	#[error("Playlist export zip error")]
	PlaylistExportZip,
	#[error("Playlist import zip error")]
	PlaylistImportZip,
	#[error("Text encoding error in playlist file `{0}` (must be UTF-8)")]
	InvalidPlaylistTextEncoding(String),
	#[error("No embedded artwork was found in `{0}`")]
	EmbeddedArtworkNotFound(PathBuf),

	#[error("Cannot use empty username")]
	EmptyUsername,
	#[error("Cannot use empty password")]
	EmptyPassword,
	#[error("Username already exists")]
	DuplicateUsername,
	#[error("Username does not exist")]
	IncorrectUsername,
	#[error("Password does not match username")]
	IncorrectPassword,
	#[error("Invalid auth token")]
	InvalidAuthToken,
	#[error("Auth token is no longer valid")]
	InvalidatedAuthToken,
	#[error("Incorrect authorization scope")]
	IncorrectAuthorizationScope,
	#[error("Failed to hash password")]
	PasswordHashing,
	#[error("Failed to encode authorization token")]
	AuthorizationTokenEncoding,
	#[error("Failed to encode Branca token")]
	BrancaTokenEncoding,
}

#[derive(Clone)]
pub struct App {
	pub socket_address: SocketAddr,
	pub web_dir_path: PathBuf,
	pub album_request_manager: album_request::Manager,
	pub ddns_manager: ddns::Manager,
	pub scanner: scanner::Scanner,
	pub index_manager: index::Manager,
	pub config_manager: config::Manager,
	pub oidc_manager: oidc::Manager,
	pub loudness_manager: loudness::Manager,
	pub peaks_manager: peaks::Manager,
	pub playlist_manager: playlist::Manager,
	pub scrobble_manager: scrobble::Manager,
	pub thumbnail_manager: thumbnail::Manager,
	pub transcode_manager: transcode::Manager,
	pub artist_image_manager: artist_image::Manager,
}

impl App {
	pub async fn new(socket_address: SocketAddr, paths: Paths) -> Result<Self, Error> {
		fs::create_dir_all(&paths.data_dir_path)
			.map_err(|e| Error::Io(paths.data_dir_path.clone(), e))?;

		fs::create_dir_all(&paths.web_dir_path)
			.map_err(|e| Error::Io(paths.web_dir_path.clone(), e))?;

		let peaks_dir_path = paths.cache_dir_path.join("peaks");
		fs::create_dir_all(&peaks_dir_path).map_err(|e| Error::Io(peaks_dir_path.clone(), e))?;

		let thumbnails_dir_path = paths.cache_dir_path.join("thumbnails");
		fs::create_dir_all(&thumbnails_dir_path)
			.map_err(|e| Error::Io(thumbnails_dir_path.clone(), e))?;

		let auth_secret_file_path = paths.data_dir_path.join("auth.secret");
		let auth_secret = Self::get_or_create_auth_secret(&auth_secret_file_path).await?;

		let config_manager = config::Manager::new(&paths.config_file_path, auth_secret).await?;
		let ddns_manager = ddns::Manager::new(config_manager.clone());
		let oidc_manager = oidc::Manager::new(config_manager.clone());
		let ndb_manager = ndb::Manager::new(&paths.data_dir_path)?;
		let index_manager = index::Manager::new(&paths.data_dir_path).await?;
		let scanner = scanner::Scanner::new(index_manager.clone(), config_manager.clone()).await?;
		let peaks_manager = peaks::Manager::new(peaks_dir_path);
		let playlist_manager = playlist::Manager::new(
			config_manager.clone(),
			index_manager.clone(),
			ndb_manager.clone(),
		);
		let scrobble_manager = scrobble::Manager::new(
			config_manager.clone(),
			index_manager.clone(),
			ndb_manager.clone(),
		);
		scrobble_manager.deliver_in_background();
		let album_request_manager = album_request::Manager::new(
			config_manager.clone(),
			index_manager.clone(),
			scanner.clone(),
			ndb_manager,
		);
		album_request_manager.follow_in_background();
		let thumbnail_manager = thumbnail::Manager::new(thumbnails_dir_path);

		let ffmpeg_path = std::env::var_os("POLARIS_FFMPEG_PATH")
			.map(PathBuf::from)
			.unwrap_or_else(|| PathBuf::from("ffmpeg"));
		let transcode_manager = transcode::Manager::new(
			paths.cache_dir_path.join("transcodes"),
			ffmpeg_path.clone(),
			config_manager.clone(),
		);

		let loudness_manager = loudness::Manager::new(
			paths.cache_dir_path.join("loudness"),
			ffmpeg_path,
			transcode_manager.clone(),
		);
		loudness_manager.measure_collection_after_scans(
			scanner.clone(),
			index_manager.clone(),
			config_manager.clone(),
		);

		let artist_image_manager = artist_image::Manager::new(
			paths.cache_dir_path.join("artist_images"),
			config_manager.clone(),
			index_manager.clone(),
		);

		let app = Self {
			socket_address,
			web_dir_path: paths.web_dir_path,
			album_request_manager,
			ddns_manager,
			scanner,
			index_manager,
			config_manager,
			oidc_manager,
			loudness_manager,
			peaks_manager,
			playlist_manager,
			scrobble_manager,
			thumbnail_manager,
			transcode_manager,
			artist_image_manager,
		};

		Ok(app)
	}

	async fn get_or_create_auth_secret(path: &Path) -> Result<auth::Secret, Error> {
		match tokio::fs::read(&path).await {
			Ok(s) => Ok(auth::Secret(
				s.try_into()
					.map_err(|_| Error::AuthenticationSecretInvalid)?,
			)),
			Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
				let mut secret = auth::Secret::default();
				OsRng.fill_bytes(secret.as_mut());
				tokio::fs::write(&path, &secret)
					.await
					.map_err(|_| Error::Io(path.to_owned(), e))?;
				Ok(secret)
			}
			Err(e) => Err(Error::Io(path.to_owned(), e)),
		}
	}
}
