use std::path::PathBuf;

use serde::{Deserialize, Serialize};

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct User {
	pub name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub admin: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub initial_password: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub hashed_password: Option<String>,
	/// Identities at single sign-on providers this user signs in with
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub oidc_identities: Vec<OidcIdentity>,
	/// Key this user got from the ListenBrainz server, to report what they listen to
	#[serde(skip_serializing_if = "Option::is_none")]
	pub listenbrainz_token: Option<String>,
}

/// Identifies a user at a single sign-on provider: the name of the provider in this
/// configuration, and the `sub` claim it identifies the user with. Unlike usernames,
/// subjects are never reassigned to other users.
#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OidcIdentity {
	pub provider: String,
	pub subject: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct MountDir {
	pub source: PathBuf,
	pub name: String,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct Config {
	#[serde(skip_serializing_if = "Option::is_none")]
	pub album_art_pattern: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub artist_art_pattern: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub scan_exclude_pattern: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub transcode_cache_size_mb: Option<u64>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub fetch_artist_images: Option<bool>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub listenbrainz_url: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub droppedneedle_url: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub droppedneedle_key: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub mount_dirs: Vec<MountDir>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ddns_update_url: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub users: Vec<User>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub public_url: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub oidc_providers: Vec<OidcProvider>,
}

#[derive(Clone, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
pub struct OidcProvider {
	pub name: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub display_name: Option<String>,
	pub issuer: String,
	pub client_id: String,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub client_secret: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub scopes: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub username_claim: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub role_claim: Option<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub allowed_roles: Vec<String>,
	#[serde(default, skip_serializing_if = "Vec::is_empty")]
	pub admin_roles: Vec<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub token_auth_method: Option<String>,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub ca_file: Option<PathBuf>,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub link_existing_users: bool,
	#[serde(default, skip_serializing_if = "std::ops::Not::not")]
	pub allow_insecure_http: bool,
	#[serde(skip_serializing_if = "Option::is_none")]
	pub session_lifetime_days: Option<u32>,
}
