use log::error;
use std::path::PathBuf;
use thiserror::Error;

use crate::app;

#[derive(Error, Debug)]
pub enum APIError {
	#[error("API version header is missing")]
	MissingAPIVersionHeader,
	#[error("Could not read API version header")]
	InvalidAPIVersionHeader,
	#[error("Could not parse API version header")]
	APIVersionHeaderParse,
	#[error("Unsupported API version")]
	UnsupportedAPIVersion,
	#[error("Could not encode authorization token")]
	AuthorizationTokenEncoding,
	#[error("Administrator permission is required")]
	AdminPermissionRequired,
	#[error("Audio file could not be opened")]
	AudioFileIO,
	#[error("Authentication is required")]
	AuthenticationRequired,
	#[error("Could not encode Branca token")]
	BrancaTokenEncoding,
	#[error("Native Database error:\n\n{0}")]
	NativeDatabase(Box<native_db::db_type::Error>),
	#[error("Directory not found: {0}")]
	DirectoryNotFound(PathBuf),
	#[error("Artist not found")]
	ArtistNotFound,
	#[error("No picture is available for this artist")]
	ArtistImageNotFound,
	#[error("Album not found")]
	AlbumNotFound,
	#[error("Genre not found")]
	GenreNotFound,
	#[error("Song not found")]
	SongNotFound,
	#[error("DDNS update query failed with HTTP status {0}")]
	DDNSUpdateRejected(u16),
	#[error("DDNS update query failed to complete: `{0}`")]
	DDNSUpdate(String),
	#[error("Cannot delete your own account")]
	DeletingOwnAccount,
	#[error("Username already exists")]
	DuplicateUsername,
	#[error("EmbeddedArtworkNotFound")]
	EmbeddedArtworkNotFound,
	#[error("EmptyUsername")]
	EmptyUsername,
	#[error("EmptyPassword")]
	EmptyPassword,
	#[error("Incorrect Credentials")]
	IncorrectCredentials,
	#[error("Internal server error")]
	Internal,
	#[error("Could not parse album art pattern")]
	InvalidAlbumArtPattern,
	#[error("Could not parse scan exclude pattern")]
	InvalidScanExcludePattern,
	#[error("Could not parse DDNS update URL")]
	InvalidDDNSURL,
	#[error("File I/O error for `{0}`:\n\n{1}")]
	Io(PathBuf, std::io::Error),
	#[error("HTTP multipart decoding error")]
	MultipartError(String, u16),
	#[error("Cannot remove your own admin privilege")]
	OwnAdminPrivilegeRemoval,
	#[error("Could not hash password")]
	PasswordHashing,
	#[error("Playlist not found")]
	PlaylistNotFound,
	#[error("Playlist export error")]
	PlaylistExportError,
	#[error("Playlist import error")]
	PlaylistImportError,
	#[error("Text encoding error in playlist file `{0}` (must be UTF-8)")]
	InvalidPlaylistTextEncoding(String),
	#[error("Could not parse search query")]
	SearchQueryParse,
	#[error("Could not decode thumbnail from flac file `{0}`:\n\n{1}")]
	ThumbnailFlacDecoding(PathBuf, metaflac::Error),
	#[error("Thumbnail file could not be opened")]
	ThumbnailFileIO,
	#[error("Unknown single sign-on provider")]
	OidcProviderNotFound,
	#[error("The single sign-on provider could not be reached or returned an invalid response")]
	OidcProviderFailure,
	#[error("This sign-in attempt has expired or was already completed")]
	OidcLoginExpired,
	#[error("The code challenge is not a base64url-encoded SHA-256 hash")]
	OidcInvalidCodeChallenge,
	#[error("Your account is not allowed to use this server")]
	OidcAccessDenied,
	#[error("A user with your name already exists on this server, but is not linked to your single sign-on account yet. The administrator of this server can allow linking them by adding `link_existing_users = true` to this provider in the configuration file (see the server log for details).")]
	OidcAccountNotLinked,
	#[error("Single sign-on is not set up correctly on this server: `public_url` must be set in its configuration")]
	OidcPublicUrlMissing,
	#[error("This server is not set up to report what you listen to")]
	ListenbrainzNotConfigured,
	#[error("This key is not valid")]
	ListenbrainzTokenRejected,
	#[error("The server which keeps track of what you listen to could not be reached")]
	ListenbrainzUnreachable,
	#[error("This server is not set up to download albums")]
	AlbumRequestsNotConfigured,
	#[error("The server which downloads albums could not be reached")]
	AlbumRequestsUnavailable,
	#[error("This album is not in the catalog")]
	CatalogAlbumNotFound,
	#[error("The catalog has no cover for this album")]
	CatalogCoverNotFound,
	#[error("This album was not requested")]
	AlbumRequestNotFound,
	#[error("Audio transcoding is not available on this server")]
	TranscodingUnavailable,
	#[error("Could not transcode audio file: {0}")]
	TranscodingFailed(PathBuf),
	#[error("Could not measure the loudness of audio file: {0}")]
	LoudnessMeasurementFailed(PathBuf),
	#[error("Could not decode thumbnail from ID3 tag in `{0}`:\n\n{1}")]
	ThumbnailId3Decoding(PathBuf, id3::Error),
	#[error("Could not decode image thumbnail in `{0}`:\n\n{1}")]
	ThumbnailImageDecoding(PathBuf, image::error::ImageError),
	#[error("Could not decode thumbnail from mp4 file `{0}`:\n\n{1}")]
	ThumbnailMp4Decoding(PathBuf, mp4ameta::Error),
	#[error("Unsupported thumbnail format: `{0}`")]
	UnsupportedThumbnailFormat(&'static str),
	#[error("Audio decoding error: `{0}`")]
	AudioDecoding(symphonia::core::errors::Error),
	#[error("Empty audio file: `{0}`")]
	AudioEmpty(PathBuf),
	#[error("User not found")]
	UserNotFound,
	#[error("Invalid virtual path: `{0}`")]
	InvalidVirtualPath(PathBuf),
	#[error("Could not map virtual->real file path: `{0}`")]
	VirtualPathNotMounted(PathBuf),
	#[error("Could not map real->virtual file path: `{0}`")]
	RealPathNotMounted(PathBuf),
}

impl From<app::Error> for APIError {
	fn from(error: app::Error) -> APIError {
		match error {
			app::Error::ThreadPoolBuilder(_) => APIError::Internal,
			app::Error::ThreadJoining(_) => APIError::Internal,

			app::Error::Io(p, e) => APIError::Io(p, e),
			app::Error::InvalidDirectory(_) => APIError::Internal,
			app::Error::FileWatch(_) => APIError::Internal,
			app::Error::Ape(_) => APIError::Internal,
			app::Error::Id3(p, e) => APIError::ThumbnailId3Decoding(p, e),
			app::Error::Metaflac(p, e) => APIError::ThumbnailFlacDecoding(p, e),
			app::Error::Mp4aMeta(p, e) => APIError::ThumbnailMp4Decoding(p, e),
			app::Error::Opus(_) => APIError::Internal,
			app::Error::Vorbis(_) => APIError::Internal,
			app::Error::VorbisCommentNotFoundInFlacFile => APIError::Internal,
			app::Error::Image(p, e) => APIError::ThumbnailImageDecoding(p, e),
			app::Error::UnsupportedFormat(f) => APIError::UnsupportedThumbnailFormat(f),

			app::Error::MediaEmpty(p) => APIError::AudioEmpty(p),
			app::Error::OidcProviderInvalid(_, _) => APIError::Internal,
			app::Error::OidcProviderNotFound => APIError::OidcProviderNotFound,
			app::Error::OidcProviderUnreachable(_) => APIError::OidcProviderFailure,
			app::Error::OidcInvalidResponse(_) => APIError::OidcProviderFailure,
			app::Error::OidcLoginExpired => APIError::OidcLoginExpired,
			app::Error::OidcInvalidCodeChallenge => APIError::OidcInvalidCodeChallenge,
			app::Error::OidcAccessDenied(_) => APIError::OidcAccessDenied,
			app::Error::OidcAccountNotLinked(_) => APIError::OidcAccountNotLinked,
			app::Error::OidcPublicUrlMissing => APIError::OidcPublicUrlMissing,
			app::Error::TranscodingUnavailable => APIError::TranscodingUnavailable,
			app::Error::Transcoding(p) => APIError::TranscodingFailed(p),
			app::Error::LoudnessMeasurement(p) => APIError::LoudnessMeasurementFailed(p),
			app::Error::LoudnessSerialization(_) => APIError::Internal,
			app::Error::MediaDecode(e) => APIError::AudioDecoding(e),
			app::Error::MediaDecoder(e) => APIError::AudioDecoding(e),
			app::Error::MediaPacket(e) => APIError::AudioDecoding(e),
			app::Error::MediaProbe(e) => APIError::AudioDecoding(e),

			app::Error::PeaksSerialization(_) => APIError::Internal,
			app::Error::PeaksDeserialization(_) => APIError::Internal,

			app::Error::NativeDatabaseCreation(_) => APIError::Internal,
			app::Error::NativeDatabase(e) => APIError::NativeDatabase(e),

			app::Error::DDNSUpdateRejected(s) => APIError::DDNSUpdateRejected(s),
			app::Error::DDNSUpdate(e) => APIError::DDNSUpdate(e),

			app::Error::AuthenticationSecretNotFound => APIError::Internal,
			app::Error::AuthenticationSecretInvalid => APIError::Internal,
			app::Error::MiscSettingsNotFound => APIError::Internal,
			app::Error::DDNSUpdateURLInvalid => APIError::InvalidDDNSURL,
			app::Error::IndexAlbumArtPatternInvalid => APIError::InvalidAlbumArtPattern,
			app::Error::ScanExcludePatternInvalid => APIError::InvalidScanExcludePattern,

			app::Error::ListenbrainzUrlInvalid => APIError::Internal,
			app::Error::ListenbrainzNotConfigured => APIError::ListenbrainzNotConfigured,
			app::Error::ListenbrainzTokenRejected => APIError::ListenbrainzTokenRejected,
			app::Error::ListenbrainzUnreachable(_) => APIError::ListenbrainzUnreachable,

			app::Error::DroppedneedleUrlInvalid => APIError::Internal,
			app::Error::DroppedneedleNotConfigured => APIError::AlbumRequestsNotConfigured,
			e @ (app::Error::DroppedneedleKeyRejected
			| app::Error::DroppedneedleUnreachable(_)) => {
				// Users are not told why, administrators need to know
				error!("{e}");
				APIError::AlbumRequestsUnavailable
			}
			app::Error::CatalogAlbumNotFound => APIError::CatalogAlbumNotFound,
			app::Error::CatalogCoverNotFound => APIError::CatalogCoverNotFound,
			app::Error::AlbumRequestNotFound => APIError::AlbumRequestNotFound,

			app::Error::ConfigDeserialization(_) => APIError::Internal,
			app::Error::ConfigSerialization(_) => APIError::Internal,
			app::Error::IndexDeserialization => APIError::Internal,
			app::Error::IndexSerialization => APIError::Internal,

			app::Error::InvalidVirtualPath(p) => APIError::InvalidVirtualPath(p),
			app::Error::VirtualPathNotMounted(p) => APIError::VirtualPathNotMounted(p),
			app::Error::RealPathNotMounted(p) => APIError::RealPathNotMounted(p),
			app::Error::UserNotFound => APIError::UserNotFound,
			app::Error::DirectoryNotFound(d) => APIError::DirectoryNotFound(d),
			app::Error::ArtistNotFound => APIError::ArtistNotFound,
			app::Error::ArtistImageNotFound => APIError::ArtistImageNotFound,
			app::Error::ArtistImageLookup(_, _) => APIError::ArtistImageNotFound,
			app::Error::AlbumNotFound => APIError::AlbumNotFound,
			app::Error::GenreNotFound => APIError::GenreNotFound,
			app::Error::SongNotFound => APIError::SongNotFound,
			app::Error::PlaylistNotFound => APIError::PlaylistNotFound,
			app::Error::PlaylistExportZip => APIError::PlaylistExportError,
			app::Error::PlaylistImportZip => APIError::PlaylistImportError,
			app::Error::InvalidPlaylistTextEncoding(s) => APIError::InvalidPlaylistTextEncoding(s),
			app::Error::SearchQueryParse => APIError::SearchQueryParse,
			app::Error::EmbeddedArtworkNotFound(_) => APIError::EmbeddedArtworkNotFound,

			app::Error::DuplicateUsername => APIError::DuplicateUsername,
			app::Error::EmptyUsername => APIError::EmptyUsername,
			app::Error::EmptyPassword => APIError::EmptyPassword,
			app::Error::IncorrectUsername => APIError::IncorrectCredentials,
			app::Error::IncorrectPassword => APIError::IncorrectCredentials,
			app::Error::InvalidAuthToken => APIError::IncorrectCredentials,
			app::Error::InvalidatedAuthToken => APIError::IncorrectCredentials,
			app::Error::IncorrectAuthorizationScope => APIError::IncorrectCredentials,
			app::Error::PasswordHashing => APIError::PasswordHashing,
			app::Error::AuthorizationTokenEncoding => APIError::AuthorizationTokenEncoding,
			app::Error::BrancaTokenEncoding => APIError::BrancaTokenEncoding,
		}
	}
}
