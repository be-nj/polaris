//! Single sign-on through OpenID Connect identity providers (Authelia, authentik, Keycloak, etc.)
//!
//! This implements the authorization code flow with PKCE. The user's browser is sent to the
//! identity provider, which sends it back with a code that is exchanged for the identity
//! of the user. Users are created on first sign-in, and recognized afterwards by their
//! identifier at the provider (`sub` claim), never by name alone.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::{
	engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
	Engine,
};
use log::{info, warn};
use rand::{rngs::OsRng, RngCore};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};
use tokio::task::spawn_blocking;

use crate::app::{auth, config, Error};

const LOGIN_LIFETIME: Duration = Duration::from_secs(10 * 60);
const APP_CODE_LIFETIME: Duration = Duration::from_secs(5 * 60);
/// How many completed sign-in attempts are remembered, to prevent them from being replayed
const MAX_COMPLETED_LOGINS: usize = 100_000;
const DISCOVERY_LIFETIME: Duration = Duration::from_secs(60 * 60);
const HTTP_TIMEOUT: Duration = Duration::from_secs(15);
const CLOCK_SKEW_SECONDS: u64 = 60;

/// Subset of the OpenID Provider Metadata document this implementation relies on
#[derive(Clone, Debug, Deserialize)]
struct Discovery {
	issuer: String,
	authorization_endpoint: String,
	token_endpoint: String,
	userinfo_endpoint: Option<String>,
	jwks_uri: String,
}

/// Public key of the provider, as published in its JSON Web Key Set
#[derive(Clone, Debug, Deserialize)]
struct Jwk {
	kty: String,
	kid: Option<String>,
	alg: Option<String>,
	#[serde(rename = "use")]
	key_use: Option<String>,
	crv: Option<String>,
	n: Option<String>,
	e: Option<String>,
	x: Option<String>,
	y: Option<String>,
}

#[derive(Deserialize)]
struct JwkSet {
	keys: Vec<Jwk>,
}

#[derive(Deserialize)]
struct TokenResponse {
	id_token: Option<String>,
	access_token: Option<String>,
}

/// A sign-in which was started but has not come back from the identity provider yet.
///
/// This is not stored by the server: it is sealed with the secret of the server and kept by
/// the browser of the user (see [`LoginStart::pending_login`]) until it comes back. Anyone
/// can start sign-ins, so storing them would let anyone exhaust the memory of the server, or
/// prevent others from signing in once a limit is reached.
#[derive(Serialize, Deserialize)]
struct PendingLogin {
	state: String,
	provider_name: String,
	redirect_uri: String,
	return_to: Option<String>,
	app_code_challenge: Option<String>,
	nonce: String,
	code_verifier: String,
}

/// A sign-in which was completed in a browser on behalf of an app, and is waiting for the
/// app to collect its session
struct AppLogin {
	code_challenge: String,
	authorization: Authorization,
	completed: Instant,
}

/// The outcome of a sign-in
#[derive(Clone, Debug)]
pub struct Authorization {
	pub username: String,
	pub token: auth::Token,
	pub is_admin: bool,
}

pub struct LoginStart {
	/// Where the browser of the user must be sent to sign in
	pub authorization_url: String,
	/// Identifies this sign-in attempt. Must be presented again to complete it.
	#[cfg_attr(not(test), allow(dead_code))]
	pub state: String,
	/// Everything needed to complete this sign-in, sealed. The browser of the user keeps it
	/// (in a cookie), and it must be presented along with the state to complete the sign-in.
	pub pending_login: String,
}

#[derive(Debug)]
pub struct Login {
	pub username: String,
	pub token: auth::Token,
	pub is_admin: bool,
	/// Location within this server the user asked to be sent to once signed in
	pub return_to: Option<String>,
	/// Set when the sign-in was made on behalf of an app. The app exchanges this code for
	/// its session with [`Manager::redeem_app_code`], and the browser is not signed in.
	pub app_code: Option<String>,
}

#[derive(Clone)]
pub struct Manager {
	config_manager: config::Manager,
	completed_logins: Arc<Mutex<CompletedLogins>>,
	app_logins: Arc<Mutex<HashMap<String, AppLogin>>>,
	discovery_cache: Arc<Mutex<HashMap<String, (Instant, Discovery)>>>,
}

impl Manager {
	pub fn new(config_manager: config::Manager) -> Self {
		Self {
			config_manager,
			completed_logins: Arc::default(),
			app_logins: Arc::default(),
			discovery_cache: Arc::default(),
		}
	}

	async fn get_provider(&self, name: &str) -> Result<config::OidcProvider, Error> {
		self.config_manager
			.get_oidc_providers()
			.await
			.into_iter()
			.find(|p| p.name == name)
			.ok_or(Error::OidcProviderNotFound)
	}

	async fn discover(&self, provider: &config::OidcProvider) -> Result<Discovery, Error> {
		{
			let cache = self.discovery_cache.lock().unwrap();
			if let Some((time, discovery)) = cache.get(&provider.issuer) {
				if time.elapsed() < DISCOVERY_LIFETIME {
					return Ok(discovery.clone());
				}
			}
		}

		let discovery = spawn_blocking({
			let provider = provider.clone();
			move || fetch_discovery(&provider)
		})
		.await??;

		self.discovery_cache
			.lock()
			.unwrap()
			.insert(provider.issuer.clone(), (Instant::now(), discovery.clone()));
		Ok(discovery)
	}

	/// Starts a sign-in with the specified provider. The identity provider will send the
	/// user back to `redirect_uri` after they have signed in.
	///
	/// `return_to` is where the user wishes to end up once signed in. It is only honored
	/// when it designates a location within this server (see [`sanitize_return_to`]).
	pub async fn begin_login(
		&self,
		provider_name: &str,
		redirect_uri: String,
		return_to: Option<&str>,
	) -> Result<LoginStart, Error> {
		let return_to = return_to.and_then(sanitize_return_to);
		self.begin(provider_name, redirect_uri, return_to, None)
			.await
	}

	/// Starts a sign-in on behalf of an app, which cannot receive its session from the
	/// browser the way the web client does. Once the user has signed in, the browser hands
	/// a single-use code over to the app, which exchanges it for its session with
	/// [`Manager::redeem_app_code`].
	///
	/// `code_challenge` is the SHA-256 hash of a secret made up by the app, encoded as
	/// base64url without padding. The code can only be redeemed by presenting that secret,
	/// so it is worthless to anything else which gets hold of it (same principle as PKCE).
	pub async fn begin_app_login(
		&self,
		provider_name: &str,
		redirect_uri: String,
		code_challenge: &str,
	) -> Result<LoginStart, Error> {
		if !is_valid_code_challenge(code_challenge) {
			return Err(Error::OidcInvalidCodeChallenge);
		}
		let code_challenge = Some(code_challenge.to_owned());
		self.begin(provider_name, redirect_uri, None, code_challenge)
			.await
	}

	async fn begin(
		&self,
		provider_name: &str,
		redirect_uri: String,
		return_to: Option<String>,
		app_code_challenge: Option<String>,
	) -> Result<LoginStart, Error> {
		let provider = self.get_provider(provider_name).await?;
		let discovery = self.discover(&provider).await?;

		let state = random_token();
		let nonce = random_token();
		let code_verifier = random_token();
		let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));

		let mut scopes = vec!["openid", "profile"];
		for scope in &provider.scopes {
			if !scopes.contains(&scope.as_str()) {
				scopes.push(scope);
			}
		}

		let query = form_urlencoded::Serializer::new(String::new())
			.append_pair("response_type", "code")
			.append_pair("client_id", &provider.client_id)
			.append_pair("redirect_uri", &redirect_uri)
			.append_pair("scope", &scopes.join(" "))
			.append_pair("state", &state)
			.append_pair("nonce", &nonce)
			.append_pair("code_challenge", &code_challenge)
			.append_pair("code_challenge_method", "S256")
			.finish();
		let separator = match discovery.authorization_endpoint.contains('?') {
			true => '&',
			false => '?',
		};
		let authorization_url = format!("{}{separator}{query}", discovery.authorization_endpoint);

		let pending_login = PendingLogin {
			state: state.clone(),
			provider_name: provider.name.clone(),
			redirect_uri,
			return_to,
			app_code_challenge,
			nonce,
			code_verifier,
		};
		let pending_login = serde_json::to_vec(&pending_login)
			.map_err(|_| Error::OidcInvalidResponse("could not save sign-in".to_owned()))?;
		let pending_login = self.config_manager.seal(&pending_login)?;

		Ok(LoginStart {
			authorization_url,
			state,
			pending_login,
		})
	}

	/// Completes a sign-in using the code sent back by the identity provider.
	/// `pending_login` is the sealed sign-in returned by [`Manager::begin_login`].
	pub async fn complete_login(
		&self,
		provider_name: &str,
		state: &str,
		code: &str,
		pending_login: &str,
	) -> Result<Login, Error> {
		let pending_login = self
			.config_manager
			.unseal(pending_login, LOGIN_LIFETIME.as_secs() as u32)
			.ok()
			.and_then(|data| serde_json::from_slice::<PendingLogin>(&data).ok())
			.filter(|l| l.state == state && l.provider_name == provider_name)
			.ok_or(Error::OidcLoginExpired)?;

		// Each sign-in attempt can only be completed once
		if !self.completed_logins.lock().unwrap().insert(state) {
			return Err(Error::OidcLoginExpired);
		}

		let provider = self.get_provider(provider_name).await?;
		let discovery = self.discover(&provider).await?;

		let return_to = pending_login.return_to.clone();
		let app_code_challenge = pending_login.app_code_challenge.clone();
		let claims = spawn_blocking({
			let provider = provider.clone();
			let code = code.to_owned();
			move || fetch_claims(&provider, &discovery, &pending_login, &code)
		})
		.await??;

		let username = claims
			.get(provider.username_claim())
			.and_then(Value::as_str)
			.map(str::trim)
			.filter(|u| !u.is_empty())
			.ok_or_else(|| {
				Error::OidcInvalidResponse(format!(
					"the `{}` claim is missing. Available claims: {}",
					provider.username_claim(),
					claim_names(&claims)
				))
			})?
			.to_owned();

		// Email addresses may be entered by users at the provider without proving they own them
		if provider.username_claim() == "email"
			&& claims.get("email_verified").and_then(Value::as_bool) != Some(true)
		{
			warn!("Rejected OpenID Connect sign-in of `{username}`, whose email address is not verified");
			return Err(Error::OidcAccessDenied(username));
		}

		let identity = config::storage::OidcIdentity {
			provider: provider.name.clone(),
			subject: claims
				.get("sub")
				.and_then(Value::as_str)
				.ok_or_else(|| Error::OidcInvalidResponse("the `sub` claim is missing".to_owned()))?
				.to_owned(),
		};

		let roles = read_roles(&claims, provider.role_claim());
		let has_any_role = |expected: &[String]| expected.iter().any(|r| roles.contains(r));

		if !provider.allowed_roles.is_empty() && !has_any_role(&provider.allowed_roles) {
			warn!(
				"Rejected OpenID Connect sign-in of `{username}`, who has none of the allowed roles (`{}` claim: {roles:?})",
				provider.role_claim()
			);
			return Err(Error::OidcAccessDenied(username));
		}

		let is_admin = match provider.admin_roles.is_empty() {
			true => None,
			false => Some(has_any_role(&provider.admin_roles)),
		};

		let session_lifetime =
			Duration::from_secs(u64::from(provider.session_lifetime_days) * 24 * 60 * 60);
		let (username, token, is_admin) = match self
			.config_manager
			.login_external(
				&identity,
				&username,
				is_admin,
				provider.link_existing_users,
				session_lifetime,
			)
			.await
		{
			Ok(login) => login,
			Err(e @ Error::OidcAccountNotLinked(_)) => {
				warn!(
					"Rejected OpenID Connect sign-in with provider `{}` as `{username}`: a user with this name exists but was not signed in with this provider account before (subject `{}`). Set `link_existing_users = true` for this provider if usernames at the provider cannot be chosen by users.",
					provider.name, identity.subject
				);
				return Err(e);
			}
			Err(e) => return Err(e),
		};
		info!(
			"User `{username}` signed in with OpenID Connect provider `{}`",
			provider.name
		);

		let app_code = app_code_challenge.map(|code_challenge| {
			let code = random_token();
			let mut app_logins = self.app_logins.lock().unwrap();
			app_logins.retain(|_, login| login.completed.elapsed() < APP_CODE_LIFETIME);
			app_logins.insert(
				code.clone(),
				AppLogin {
					code_challenge,
					authorization: Authorization {
						username: username.clone(),
						token: token.clone(),
						is_admin,
					},
					completed: Instant::now(),
				},
			);
			code
		});

		Ok(Login {
			username,
			token,
			is_admin,
			return_to,
			app_code,
		})
	}

	/// Hands over the session of a sign-in made on behalf of an app (see
	/// [`Manager::begin_app_login`]). `code_verifier` is the secret whose hash was presented
	/// when starting the sign-in. Each code can only be used once, whether this succeeds
	/// or not.
	pub fn redeem_app_code(&self, code: &str, code_verifier: &str) -> Result<Authorization, Error> {
		let app_login = self.app_logins.lock().unwrap().remove(code);
		let app_login = app_login
			.filter(|l| l.completed.elapsed() < APP_CODE_LIFETIME)
			.ok_or(Error::OidcLoginExpired)?;
		let code_challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()));
		if code_challenge != app_login.code_challenge {
			return Err(Error::OidcLoginExpired);
		}
		Ok(app_login.authorization)
	}
}

/// Sign-in attempts which were completed recently. Older ones have expired anyway.
#[derive(Default)]
struct CompletedLogins {
	states: std::collections::HashSet<String>,
	order: std::collections::VecDeque<(Instant, String)>,
}

impl CompletedLogins {
	/// Returns false if the sign-in attempt was already completed
	fn insert(&mut self, state: &str) -> bool {
		while let Some((completed, _)) = self.order.front() {
			if completed.elapsed() < LOGIN_LIFETIME && self.order.len() < MAX_COMPLETED_LOGINS {
				break;
			}
			if let Some((_, state)) = self.order.pop_front() {
				self.states.remove(&state);
			}
		}
		if !self.states.insert(state.to_owned()) {
			return false;
		}
		self.order.push_back((Instant::now(), state.to_owned()));
		true
	}
}

/// Whether this could be a SHA-256 hash encoded as base64url without padding
fn is_valid_code_challenge(code_challenge: &str) -> bool {
	URL_SAFE_NO_PAD
		.decode(code_challenge)
		.is_ok_and(|hash| hash.len() == 32)
}

/// Accepts locations a user may be sent to after signing in, which must be within this
/// server. Anything a browser could interpret as leading to another site is rejected,
/// otherwise links to this server could be crafted to redirect to arbitrary websites.
pub fn sanitize_return_to(return_to: &str) -> Option<String> {
	const MAX_LENGTH: usize = 2000;
	// Only absolute paths are within this server for sure. Two leading slashes begin a
	// host name, and browsers treat backslashes like slashes.
	let is_absolute_path = return_to.starts_with('/') && !return_to.starts_with("//");
	// Browsers remove tabs and line breaks from URLs before interpreting them
	let has_forbidden_character = return_to.chars().any(|c| c == '\\' || c.is_control());
	if is_absolute_path && !has_forbidden_character && return_to.len() <= MAX_LENGTH {
		Some(return_to.to_owned())
	} else {
		None
	}
}

fn random_token() -> String {
	let mut bytes = [0u8; 32];
	OsRng.fill_bytes(&mut bytes);
	URL_SAFE_NO_PAD.encode(bytes)
}

fn claim_names(claims: &Value) -> String {
	claims
		.as_object()
		.map(|c| c.keys().cloned().collect::<Vec<_>>().join(", "))
		.unwrap_or_default()
}

fn make_agent(provider: &config::OidcProvider) -> Result<ureq::Agent, Error> {
	let mut builder = ureq::Agent::config_builder()
		.timeout_global(Some(HTTP_TIMEOUT))
		.http_status_as_error(false);

	if let Some(ca_file) = &provider.ca_file {
		let pem = std::fs::read(ca_file).map_err(|e| Error::Io(ca_file.clone(), e))?;
		let certificates = ureq::tls::parse_pem(&pem)
			.filter_map(|item| match item {
				Ok(ureq::tls::PemItem::Certificate(certificate)) => Some(certificate),
				_ => None,
			})
			.collect::<Vec<_>>();
		if certificates.is_empty() {
			return Err(Error::OidcProviderInvalid(
				provider.name.clone(),
				"`ca_file` does not contain any PEM certificate".to_owned(),
			));
		}
		let tls_config = ureq::tls::TlsConfig::builder()
			.root_certs(ureq::tls::RootCerts::Specific(Arc::new(certificates)))
			.build();
		builder = builder.tls_config(tls_config);
	}

	Ok(builder.build().into())
}

fn read_json_response(
	response: Result<http::Response<ureq::Body>, ureq::Error>,
	description: &str,
) -> Result<Value, Error> {
	let mut response = response
		.map_err(|e| Error::OidcProviderUnreachable(format!("{description} failed: {e}")))?;
	let status = response.status();
	let body = response
		.body_mut()
		.read_to_string()
		.map_err(|e| Error::OidcProviderUnreachable(format!("{description} failed: {e}")))?;
	if !status.is_success() {
		let excerpt = body.chars().take(500).collect::<String>();
		return Err(Error::OidcProviderUnreachable(format!(
			"{description} was rejected with status {status}: {excerpt}"
		)));
	}
	serde_json::from_str(&body)
		.map_err(|_| Error::OidcInvalidResponse(format!("{description} did not return JSON")))
}

fn fetch_discovery(provider: &config::OidcProvider) -> Result<Discovery, Error> {
	let issuer = provider.issuer.trim_end_matches('/');
	if !issuer.starts_with("https://") {
		warn!(
			"OpenID Connect provider `{}` is not using HTTPS, sign-ins can be tampered with",
			provider.name
		);
	}

	let url = format!("{issuer}/.well-known/openid-configuration");
	let agent = make_agent(provider)?;
	let document = read_json_response(agent.get(&url).call(), "Provider discovery")?;
	let discovery = serde_json::from_value::<Discovery>(document).map_err(|e| {
		Error::OidcInvalidResponse(format!("provider discovery document is incomplete: {e}"))
	})?;

	if discovery.issuer.trim_end_matches('/') != issuer {
		return Err(Error::OidcInvalidResponse(format!(
			"provider identifies as `{}`, which does not match the configured issuer `{}`",
			discovery.issuer, provider.issuer
		)));
	}

	Ok(discovery)
}

/// Exchanges an authorization code for the claims describing the user who signed in.
fn fetch_claims(
	provider: &config::OidcProvider,
	discovery: &Discovery,
	pending_login: &PendingLogin,
	code: &str,
) -> Result<Value, Error> {
	let agent = make_agent(provider)?;

	let mut form = vec![
		("grant_type", "authorization_code"),
		("code", code),
		("redirect_uri", &pending_login.redirect_uri),
		("code_verifier", &pending_login.code_verifier),
	];
	let mut request = agent.post(&discovery.token_endpoint);
	match (&provider.client_secret, provider.token_auth_method) {
		(Some(secret), config::TokenAuthMethod::ClientSecretBasic) => {
			let encode =
				|s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
			let credentials = format!("{}:{}", encode(&provider.client_id), encode(secret));
			let credentials = STANDARD.encode(credentials);
			request = request.header("Authorization", format!("Basic {credentials}"));
		}
		(Some(secret), config::TokenAuthMethod::ClientSecretPost) => {
			form.push(("client_id", &provider.client_id));
			form.push(("client_secret", secret));
		}
		(None, _) => form.push(("client_id", &provider.client_id)),
	}

	let token_response = read_json_response(request.send_form(form), "Token request")?;
	let token_response = serde_json::from_value::<TokenResponse>(token_response)
		.map_err(|e| Error::OidcInvalidResponse(format!("malformed token response: {e}")))?;

	let id_token = token_response
		.id_token
		.ok_or_else(|| Error::OidcInvalidResponse("no ID token was issued".to_owned()))?;
	let keys = fetch_keys(&agent, discovery)?;
	let mut claims = verify_jwt(&id_token, &keys)
		.map_err(|e| Error::OidcInvalidResponse(format!("invalid ID token: {e}")))?;
	let now = SystemTime::now()
		.duration_since(UNIX_EPOCH)
		.unwrap_or_default()
		.as_secs();
	validate_id_token(
		&claims,
		&discovery.issuer,
		&provider.client_id,
		&pending_login.nonce,
		now,
	)
	.map_err(Error::OidcInvalidResponse)?;

	// Providers are free to leave most claims out of the ID token, and to only offer them
	// through the UserInfo endpoint.
	if let (Some(endpoint), Some(access_token)) =
		(&discovery.userinfo_endpoint, &token_response.access_token)
	{
		let request = agent
			.get(endpoint)
			.header("Authorization", format!("Bearer {access_token}"));
		let user_info = read_json_response(request.call(), "UserInfo request")?;
		if user_info.get("sub") != claims.get("sub") {
			return Err(Error::OidcInvalidResponse(
				"UserInfo describes a different user than the ID token".to_owned(),
			));
		}
		if let (Some(claims), Value::Object(user_info)) = (claims.as_object_mut(), user_info) {
			for (name, value) in user_info {
				claims.entry(name).or_insert(value);
			}
		}
	}

	// Some providers (notably Keycloak, for roles) only describe parts of the user in the
	// access token. Access tokens are opaque as far as OpenID Connect is concerned, but in
	// practice they are often JWTs signed with the same keys as the ID token. Their claims
	// are only used when this is the case.
	let access_token_claims = token_response
		.access_token
		.as_deref()
		.and_then(|token| verify_jwt(token, &keys).ok());
	if let (Some(claims), Some(Value::Object(access_token_claims))) =
		(claims.as_object_mut(), access_token_claims)
	{
		for (name, value) in access_token_claims {
			claims.entry(name).or_insert(value);
		}
	}

	Ok(claims)
}

fn fetch_keys(agent: &ureq::Agent, discovery: &Discovery) -> Result<Vec<Jwk>, Error> {
	let document = read_json_response(agent.get(&discovery.jwks_uri).call(), "Key set request")?;
	let key_set = serde_json::from_value::<JwkSet>(document)
		.map_err(|e| Error::OidcInvalidResponse(format!("malformed key set: {e}")))?;
	Ok(key_set.keys)
}

/// Verifies the signature of a JWT (such as an ID token) against the public keys of the
/// provider, and returns its claims.
///
/// Only asymmetric algorithms are accepted. In particular, unsigned tokens (`none`) and
/// tokens signed with a shared secret (`HS256`, etc.) are rejected.
fn verify_jwt(token: &str, keys: &[Jwk]) -> Result<Value, String> {
	use ring::signature;

	let mut segments = token.split('.');
	let (Some(header), Some(payload), Some(signature_segment), None) = (
		segments.next(),
		segments.next(),
		segments.next(),
		segments.next(),
	) else {
		return Err("the token is not a signed JWT".to_owned());
	};
	let decode = |segment: &str| {
		URL_SAFE_NO_PAD
			.decode(segment.trim_end_matches('='))
			.map_err(|_| "the token is not valid base64".to_owned())
	};
	let header = serde_json::from_slice::<Value>(&decode(header)?)
		.map_err(|_| "the token header is not JSON".to_owned())?;
	let algorithm = header
		.get("alg")
		.and_then(Value::as_str)
		.unwrap_or_default();
	let key_id = header.get("kid").and_then(Value::as_str);
	let signed_message = &token[..header_len(token)];
	let token_signature = decode(signature_segment)?;

	let (key_type, curve): (&str, Option<&str>) = match algorithm {
		"RS256" | "RS384" | "RS512" | "PS256" | "PS384" | "PS512" => ("RSA", None),
		"ES256" => ("EC", Some("P-256")),
		"ES384" => ("EC", Some("P-384")),
		"EdDSA" => ("OKP", Some("Ed25519")),
		_ => {
			return Err(format!(
				"the token is signed with an unsupported algorithm (`{algorithm}`)"
			))
		}
	};

	let candidates = keys.iter().filter(|key| {
		key.kty == key_type
			&& key.key_use.as_deref().is_none_or(|u| u == "sig")
			&& key.alg.as_deref().is_none_or(|a| a == algorithm)
			&& (curve.is_none() || key.crv.as_deref() == curve)
			&& (key_id.is_none() || key.kid.as_deref() == key_id)
	});

	let decode_component = |component: &Option<String>| {
		component
			.as_deref()
			.and_then(|c| URL_SAFE_NO_PAD.decode(c.trim_end_matches('=')).ok())
	};

	let is_valid = |key: &Jwk| -> bool {
		let message = signed_message.as_bytes();
		match key_type {
			"RSA" => {
				let (Some(n), Some(e)) = (decode_component(&key.n), decode_component(&key.e))
				else {
					return false;
				};
				let parameters: &signature::RsaParameters = match algorithm {
					"RS256" => &signature::RSA_PKCS1_2048_8192_SHA256,
					"RS384" => &signature::RSA_PKCS1_2048_8192_SHA384,
					"RS512" => &signature::RSA_PKCS1_2048_8192_SHA512,
					"PS256" => &signature::RSA_PSS_2048_8192_SHA256,
					"PS384" => &signature::RSA_PSS_2048_8192_SHA384,
					_ => &signature::RSA_PSS_2048_8192_SHA512,
				};
				signature::RsaPublicKeyComponents { n: &n, e: &e }
					.verify(parameters, message, &token_signature)
					.is_ok()
			}
			"EC" => {
				let (Some(x), Some(y)) = (decode_component(&key.x), decode_component(&key.y))
				else {
					return false;
				};
				let point = [&[0x04u8][..], &x, &y].concat();
				let verification: &dyn signature::VerificationAlgorithm = match algorithm {
					"ES256" => &signature::ECDSA_P256_SHA256_FIXED,
					_ => &signature::ECDSA_P384_SHA384_FIXED,
				};
				signature::UnparsedPublicKey::new(verification, point)
					.verify(message, &token_signature)
					.is_ok()
			}
			_ => {
				let Some(x) = decode_component(&key.x) else {
					return false;
				};
				signature::UnparsedPublicKey::new(&signature::ED25519, x)
					.verify(message, &token_signature)
					.is_ok()
			}
		}
	};

	if !candidates.into_iter().any(is_valid) {
		return Err(
			"the token signature could not be verified with the keys of the provider".to_owned(),
		);
	}

	match serde_json::from_slice::<Value>(&decode(payload)?) {
		Ok(claims) if claims.is_object() => Ok(claims),
		_ => Err("the token does not contain claims".to_owned()),
	}
}

/// Length of the signed part of a JWT (`header.payload`)
fn header_len(token: &str) -> usize {
	token.rfind('.').unwrap_or(token.len())
}

fn validate_id_token(
	claims: &Value,
	issuer: &str,
	client_id: &str,
	nonce: &str,
	now: u64,
) -> Result<(), String> {
	if claims.get("iss").and_then(Value::as_str) != Some(issuer) {
		return Err("the ID token was issued by an unexpected issuer".to_owned());
	}

	let is_intended_audience = match claims.get("aud") {
		Some(Value::String(audience)) => audience == client_id,
		Some(Value::Array(audiences)) => audiences.iter().any(|a| a.as_str() == Some(client_id)),
		_ => false,
	};
	if !is_intended_audience {
		return Err("the ID token was issued for a different client".to_owned());
	}

	// Tokens intended for several clients must say which of them requested it
	let has_several_audiences = matches!(claims.get("aud"), Some(Value::Array(a)) if a.len() > 1);
	let authorized_party = claims.get("azp").and_then(Value::as_str);
	if (has_several_audiences || authorized_party.is_some()) && authorized_party != Some(client_id)
	{
		return Err("the ID token was issued for a different client".to_owned());
	}

	match claims.get("exp").and_then(Value::as_u64) {
		Some(expiration) if expiration + CLOCK_SKEW_SECONDS > now => (),
		_ => return Err("the ID token has expired".to_owned()),
	}

	if claims.get("nonce").and_then(Value::as_str) != Some(nonce) {
		return Err("the ID token does not belong to this sign-in attempt".to_owned());
	}

	if claims.get("sub").and_then(Value::as_str).is_none() {
		return Err("the ID token does not identify a user".to_owned());
	}

	Ok(())
}

/// Finds a claim by name. Claims nested within other claims can be reached with a
/// `.`-separated path (eg. `realm_access.roles`); a literal `.` is written `\.`.
fn lookup_claim<'a>(claims: &'a Value, path: &str) -> Option<&'a Value> {
	if let Some(claim) = claims.get(path) {
		return Some(claim);
	}

	const ESCAPED_DOT: &str = "\u{0}";
	let escaped_path = path.replace("\\.", ESCAPED_DOT);
	let mut claim = claims;
	for segment in escaped_path.split('.') {
		claim = claim.get(segment.replace(ESCAPED_DOT, "."))?;
	}
	Some(claim)
}

fn read_roles(claims: &Value, role_claim: &str) -> Vec<String> {
	match lookup_claim(claims, role_claim) {
		Some(Value::Array(roles)) => roles
			.iter()
			.filter_map(|r| r.as_str().map(str::to_owned))
			.collect(),
		Some(Value::String(role)) => vec![role.clone()],
		_ => Vec::new(),
	}
}

/// A minimal OpenID Connect identity provider to test against
#[cfg(test)]
pub mod mock {
	use std::collections::HashMap;
	use std::sync::{Arc, Mutex};

	use axum::{
		body::Bytes,
		extract::State,
		http::{HeaderMap, StatusCode},
		routing::{get, post},
		Json, Router,
	};
	use base64::{
		engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
		Engine,
	};
	use ring::{
		rand::SystemRandom,
		signature::{EcdsaKeyPair, KeyPair, ECDSA_P256_SHA256_FIXED_SIGNING},
	};
	use serde_json::{json, Map, Value};
	use sha2::{Digest, Sha256};

	use crate::app::config::storage;

	const KEY_ID: &str = "mock-key";

	pub const CLIENT_ID: &str = "polaris";
	pub const CLIENT_SECRET: &str = "s3cr3t/with+special&chars";

	struct Grant {
		nonce: String,
		code_challenge: String,
		redirect_uri: String,
	}

	#[derive(Default)]
	struct Inner {
		issuer: String,
		user_claims: Map<String, Value>,
		id_token_overrides: Map<String, Value>,
		claims_in_id_token: bool,
		access_token_claims: Option<Value>,
		expects_client_secret_post: bool,
		grants: HashMap<String, Grant>,
		access_tokens: Vec<String>,
		num_grants: usize,
		signature_tampering: Option<SignatureTampering>,
	}

	/// Ways in which the provider can issue improperly signed tokens
	#[derive(Clone, Copy, Debug)]
	pub enum SignatureTampering {
		/// Signed with another key than the published one
		WrongKey,
		/// Not signed at all (`alg: none`)
		Unsigned,
		/// Signed with a shared secret (`HS256`), using the public key as the secret
		SymmetricAlgorithm,
	}

	#[derive(Clone)]
	pub struct Provider {
		pub issuer: String,
		inner: Arc<Mutex<Inner>>,
		key: Arc<EcdsaKeyPair>,
		other_key: Arc<EcdsaKeyPair>,
	}

	fn generate_key() -> Arc<EcdsaKeyPair> {
		let rng = SystemRandom::new();
		let pkcs8 = EcdsaKeyPair::generate_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, &rng).unwrap();
		Arc::new(
			EcdsaKeyPair::from_pkcs8(&ECDSA_P256_SHA256_FIXED_SIGNING, pkcs8.as_ref(), &rng)
				.unwrap(),
		)
	}

	impl Provider {
		pub async fn start() -> Self {
			let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
			let issuer = format!("http://{}", listener.local_addr().unwrap());
			let inner = Arc::new(Mutex::new(Inner {
				issuer: issuer.clone(),
				..Default::default()
			}));
			let provider = Self {
				issuer,
				inner,
				key: generate_key(),
				other_key: generate_key(),
			};

			let router = Router::new()
				.route("/.well-known/openid-configuration", get(discovery))
				.route("/token", post(token))
				.route("/userinfo", get(user_info))
				.route("/jwks", get(key_set))
				.with_state(provider.clone());
			tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

			provider.set_user("alice", &[]);
			provider
		}

		pub fn config(&self, name: &str) -> storage::OidcProvider {
			storage::OidcProvider {
				name: name.to_owned(),
				issuer: self.issuer.clone(),
				client_id: CLIENT_ID.to_owned(),
				client_secret: Some(CLIENT_SECRET.to_owned()),
				..Default::default()
			}
		}

		/// Sets who is signed in at the provider.
		pub fn set_user(&self, username: &str, groups: &[&str]) {
			self.set_user_claims(json!({
				"sub": format!("id-of-{username}"),
				"preferred_username": username,
				"groups": groups,
			}));
		}

		pub fn set_user_claims(&self, claims: Value) {
			self.inner.lock().unwrap().user_claims = claims.as_object().unwrap().clone();
		}

		/// Makes the provider issue ID tokens with tampered claims.
		pub fn override_id_token_claim(&self, name: &str, value: Value) {
			let mut inner = self.inner.lock().unwrap();
			inner.id_token_overrides.insert(name.to_owned(), value);
		}

		/// Whether user claims are part of ID tokens, or only available from UserInfo.
		pub fn include_claims_in_id_token(&self, include: bool) {
			self.inner.lock().unwrap().claims_in_id_token = include;
		}

		/// Makes the provider issue JWT access tokens carrying the specified claims.
		pub fn set_access_token_claims(&self, claims: Value) {
			self.inner.lock().unwrap().access_token_claims = Some(claims);
		}

		/// Makes the provider issue improperly signed tokens.
		pub fn tamper_with_signatures(&self, tampering: SignatureTampering) {
			self.inner.lock().unwrap().signature_tampering = Some(tampering);
		}

		/// Signs claims into a JWT, the way this provider is currently set up to.
		fn sign(&self, claims: &Value, tampering: Option<SignatureTampering>) -> String {
			let encode = |value: &Value| URL_SAFE_NO_PAD.encode(value.to_string());
			let algorithm = match tampering {
				Some(SignatureTampering::Unsigned) => "none",
				Some(SignatureTampering::SymmetricAlgorithm) => "HS256",
				_ => "ES256",
			};
			let header = json!({ "alg": algorithm, "typ": "JWT", "kid": KEY_ID });
			let message = format!("{}.{}", encode(&header), encode(claims));
			let signature = match tampering {
				Some(SignatureTampering::Unsigned) => Vec::new(),
				Some(SignatureTampering::SymmetricAlgorithm) => {
					let secret = ring::hmac::Key::new(
						ring::hmac::HMAC_SHA256,
						self.key.public_key().as_ref(),
					);
					ring::hmac::sign(&secret, message.as_bytes())
						.as_ref()
						.to_vec()
				}
				Some(SignatureTampering::WrongKey) => self
					.other_key
					.sign(&SystemRandom::new(), message.as_bytes())
					.unwrap()
					.as_ref()
					.to_vec(),
				None => self
					.key
					.sign(&SystemRandom::new(), message.as_bytes())
					.unwrap()
					.as_ref()
					.to_vec(),
			};
			format!("{message}.{}", URL_SAFE_NO_PAD.encode(signature))
		}

		pub fn expect_client_secret_post(&self) {
			self.inner.lock().unwrap().expects_client_secret_post = true;
		}

		/// Plays the part of the user signing in at the provider. Validates the
		/// authorization request, and returns the code the user is sent back with.
		pub fn authorize(&self, authorization_url: &str) -> String {
			let (endpoint, query) = authorization_url.split_once('?').unwrap();
			assert_eq!(endpoint, format!("{}/authorize", self.issuer));
			let params = form_urlencoded::parse(query.as_bytes())
				.into_owned()
				.collect::<HashMap<_, _>>();
			assert_eq!(params["response_type"], "code");
			assert_eq!(params["client_id"], CLIENT_ID);
			assert_eq!(params["code_challenge_method"], "S256");
			assert!(params["scope"].split(' ').any(|s| s == "openid"));
			assert!(params["state"].len() >= 32);

			let mut inner = self.inner.lock().unwrap();
			inner.num_grants += 1;
			let code = format!("code-{}", inner.num_grants);
			inner.grants.insert(
				code.clone(),
				Grant {
					nonce: params["nonce"].clone(),
					code_challenge: params["code_challenge"].clone(),
					redirect_uri: params["redirect_uri"].clone(),
				},
			);
			code
		}
	}

	async fn discovery(State(provider): State<Provider>) -> Json<Value> {
		let issuer = &provider.issuer;
		Json(json!({
			"issuer": issuer,
			"authorization_endpoint": format!("{issuer}/authorize"),
			"token_endpoint": format!("{issuer}/token"),
			"userinfo_endpoint": format!("{issuer}/userinfo"),
			"jwks_uri": format!("{issuer}/jwks"),
		}))
	}

	async fn key_set(State(provider): State<Provider>) -> Json<Value> {
		// Uncompressed point: 0x04, then the X and Y coordinates
		let point = provider.key.public_key().as_ref();
		Json(json!({ "keys": [{
			"kty": "EC",
			"crv": "P-256",
			"kid": KEY_ID,
			"use": "sig",
			"alg": "ES256",
			"x": URL_SAFE_NO_PAD.encode(&point[1..33]),
			"y": URL_SAFE_NO_PAD.encode(&point[33..65]),
		}]}))
	}

	fn rejection(error: &str) -> (StatusCode, Json<Value>) {
		(StatusCode::BAD_REQUEST, Json(json!({ "error": error })))
	}

	async fn token(
		State(provider): State<Provider>,
		headers: HeaderMap,
		body: Bytes,
	) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
		let form = form_urlencoded::parse(&body)
			.into_owned()
			.collect::<HashMap<_, _>>();
		let mut inner = provider.inner.lock().unwrap();

		let is_authenticated = if inner.expects_client_secret_post {
			form.get("client_id").map(String::as_str) == Some(CLIENT_ID)
				&& form.get("client_secret").map(String::as_str) == Some(CLIENT_SECRET)
		} else {
			let encode =
				|s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect::<String>();
			let credentials = format!("{}:{}", encode(CLIENT_ID), encode(CLIENT_SECRET));
			let expected = format!("Basic {}", STANDARD.encode(credentials));
			headers.get("Authorization").and_then(|h| h.to_str().ok()) == Some(&expected)
		};
		if !is_authenticated {
			return Err(rejection("invalid_client"));
		}

		if form.get("grant_type").map(String::as_str) != Some("authorization_code") {
			return Err(rejection("unsupported_grant_type"));
		}

		// Codes are single use
		let code = form.get("code").cloned().unwrap_or_default();
		let grant = inner
			.grants
			.remove(&code)
			.ok_or(rejection("invalid_grant"))?;

		let verifier = form.get("code_verifier").cloned().unwrap_or_default();
		let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
		if challenge != grant.code_challenge
			|| form.get("redirect_uri") != Some(&grant.redirect_uri)
		{
			return Err(rejection("invalid_grant"));
		}

		let now = std::time::SystemTime::now()
			.duration_since(std::time::UNIX_EPOCH)
			.unwrap()
			.as_secs();
		let mut claims = Map::new();
		if inner.claims_in_id_token {
			claims.extend(inner.user_claims.clone());
		}
		claims.insert("iss".to_owned(), json!(inner.issuer));
		claims.insert("aud".to_owned(), json!(CLIENT_ID));
		claims.insert("sub".to_owned(), inner.user_claims["sub"].clone());
		claims.insert("iat".to_owned(), json!(now));
		claims.insert("exp".to_owned(), json!(now + 300));
		claims.insert("nonce".to_owned(), json!(grant.nonce));
		claims.extend(inner.id_token_overrides.clone());

		let tampering = inner.signature_tampering;
		let id_token = provider.sign(&Value::Object(claims), tampering);

		let access_token = match &inner.access_token_claims {
			Some(claims) => {
				let mut claims = claims.clone();
				claims["jti"] = json!(format!("access-token-for-{code}"));
				provider.sign(&claims, tampering)
			}
			None => format!("access-token-for-{code}"),
		};
		inner.access_tokens.push(access_token.clone());

		Ok(Json(json!({
			"access_token": access_token,
			"token_type": "Bearer",
			"expires_in": 300,
			"id_token": id_token,
		})))
	}

	async fn user_info(
		State(provider): State<Provider>,
		headers: HeaderMap,
	) -> Result<Json<Value>, StatusCode> {
		let inner = provider.inner.lock().unwrap();
		let is_authorized = headers
			.get("Authorization")
			.and_then(|h| h.to_str().ok())
			.and_then(|h| h.strip_prefix("Bearer "))
			.is_some_and(|token| inner.access_tokens.iter().any(|t| t == token));
		if !is_authorized {
			return Err(StatusCode::UNAUTHORIZED);
		}
		Ok(Json(Value::Object(inner.user_claims.clone())))
	}
}

#[cfg(test)]
mod test {
	use serde_json::json;

	use super::*;
	use crate::app::config::storage;
	use crate::app::test::ContextBuilder;
	use crate::test_name;

	const REDIRECT_URI: &str = "https://polaris.example.com/api/oidc/test/callback";

	struct Context {
		provider: mock::Provider,
		manager: Manager,
		config_manager: config::Manager,
	}

	impl Context {
		async fn new(test_name: String, configure: fn(&mut storage::OidcProvider)) -> Self {
			let provider = mock::Provider::start().await;
			let ctx = ContextBuilder::new(test_name)
				.user("existing-admin", "password", true)
				.build()
				.await;

			let mut provider_config = provider.config("test");
			configure(&mut provider_config);
			let mut config = storage::Config::from(ctx.config_manager.get_config().await);
			config.oidc_providers = vec![provider_config];
			ctx.config_manager.apply_config(config).await.unwrap();

			Self {
				provider,
				manager: Manager::new(ctx.config_manager.clone()),
				config_manager: ctx.config_manager,
			}
		}

		async fn login(&self) -> Result<Login, Error> {
			let start = self
				.manager
				.begin_login("test", REDIRECT_URI.to_owned(), None)
				.await?;
			let code = self.provider.authorize(&start.authorization_url);
			self.manager
				.complete_login("test", &start.state, &code, &start.pending_login)
				.await
		}
	}

	#[tokio::test]
	async fn creates_users_on_first_login() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user("alice", &[]);

		assert!(ctx.config_manager.get_user("alice").await.is_err());
		let login = ctx.login().await.unwrap();
		assert_eq!(login.username, "alice");
		assert!(!login.is_admin);

		let authorization = ctx
			.config_manager
			.authenticate(&login.token, auth::Scope::PolarisAuth)
			.await
			.unwrap();
		assert_eq!(authorization.username, "alice");

		// Later logins reuse the same user, and keep earlier tokens valid
		let user = ctx.config_manager.get_user("alice").await.unwrap();
		ctx.login().await.unwrap();
		assert_eq!(ctx.config_manager.get_user("alice").await.unwrap(), user);
		assert_eq!(ctx.config_manager.get_users().await.len(), 2);
	}

	#[tokio::test]
	async fn does_not_take_over_existing_users() {
		// Users can often pick their own username at the provider
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user("existing-admin", &[]);
		let result = ctx.login().await;
		assert!(
			matches!(result, Err(Error::OidcAccountNotLinked(_))),
			"{result:?}"
		);
		let user = ctx.config_manager.get_user("existing-admin").await.unwrap();
		assert!(user.oidc_identities.is_empty());
	}

	#[tokio::test]
	async fn links_existing_users_when_allowed() {
		let ctx = Context::new(test_name!(), |p| p.link_existing_users = true).await;
		ctx.provider.set_user("existing-admin", &[]);
		let login = ctx.login().await.unwrap();
		assert_eq!(login.username, "existing-admin");
		// Without admin roles configured, administrator status is left alone
		assert!(login.is_admin);

		// Once linked, the user cannot be taken over by another account of the provider
		ctx.provider.set_user_claims(json!({
			"sub": "someone-else",
			"preferred_username": "existing-admin",
		}));
		let result = ctx.login().await;
		assert!(
			matches!(result, Err(Error::OidcAccountNotLinked(_))),
			"{result:?}"
		);
	}

	#[tokio::test]
	async fn recognizes_users_by_subject() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider
			.set_user_claims(json!({ "sub": "1234", "preferred_username": "alice" }));
		assert_eq!(ctx.login().await.unwrap().username, "alice");

		// Renamed at the provider: still the same user
		ctx.provider
			.set_user_claims(json!({ "sub": "1234", "preferred_username": "alicia" }));
		assert_eq!(ctx.login().await.unwrap().username, "alice");
		assert!(ctx.config_manager.get_user("alicia").await.is_err());

		// Someone else taking the old name at the provider does not become alice
		ctx.provider
			.set_user_claims(json!({ "sub": "5678", "preferred_username": "alice" }));
		let result = ctx.login().await;
		assert!(
			matches!(result, Err(Error::OidcAccountNotLinked(_))),
			"{result:?}"
		);
	}

	#[tokio::test]
	async fn sessions_expire() {
		let ctx = Context::new(test_name!(), |p| p.session_lifetime_days = Some(7)).await;
		let login = ctx.login().await.unwrap();
		let authorization = ctx
			.config_manager
			.authenticate(&login.token, auth::Scope::PolarisAuth)
			.await
			.unwrap();
		let expires = authorization.expires.unwrap();
		let expected = auth::now() + 7 * 24 * 60 * 60;
		assert!(expires.abs_diff(expected) < 60, "{expires} vs {expected}");
	}

	#[tokio::test]
	async fn rejects_improperly_signed_tokens() {
		for tampering in [
			mock::SignatureTampering::WrongKey,
			mock::SignatureTampering::Unsigned,
			mock::SignatureTampering::SymmetricAlgorithm,
		] {
			let ctx = Context::new(format!("{}-{tampering:?}", test_name!()), |_| ()).await;
			ctx.provider.tamper_with_signatures(tampering);
			let result = ctx.login().await;
			assert!(
				matches!(result, Err(Error::OidcInvalidResponse(_))),
				"{tampering:?}: {result:?}"
			);
			assert!(ctx.config_manager.get_user("alice").await.is_err());
		}
	}

	#[tokio::test]
	async fn requires_verified_email_addresses() {
		let ctx = Context::new(test_name!(), |p| {
			p.username_claim = Some("email".to_owned())
		})
		.await;
		ctx.provider
			.set_user_claims(json!({ "sub": "1", "email": "alice@example.com" }));
		assert!(matches!(ctx.login().await, Err(Error::OidcAccessDenied(_))));
		ctx.provider.set_user_claims(json!({
			"sub": "1",
			"email": "alice@example.com",
			"email_verified": false,
		}));
		assert!(matches!(ctx.login().await, Err(Error::OidcAccessDenied(_))));
		ctx.provider.set_user_claims(json!({
			"sub": "1",
			"email": "alice@example.com",
			"email_verified": true,
		}));
		assert_eq!(ctx.login().await.unwrap().username, "alice@example.com");
	}

	#[tokio::test]
	async fn reads_claims_from_id_token_or_user_info() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		for claims_in_id_token in [true, false] {
			ctx.provider.include_claims_in_id_token(claims_in_id_token);
			assert_eq!(ctx.login().await.unwrap().username, "alice");
		}
	}

	#[tokio::test]
	async fn supports_client_secret_post() {
		let ctx = Context::new(test_name!(), |p| {
			p.token_auth_method = Some("client_secret_post".to_owned())
		})
		.await;
		ctx.provider.expect_client_secret_post();
		assert_eq!(ctx.login().await.unwrap().username, "alice");
	}

	#[tokio::test]
	async fn rejects_wrong_client_secret() {
		let ctx = Context::new(test_name!(), |p| p.client_secret = Some("wrong".to_owned())).await;
		let result = ctx.login().await;
		assert!(matches!(result, Err(Error::OidcProviderUnreachable(_))));
		assert!(ctx.config_manager.get_user("alice").await.is_err());
	}

	#[tokio::test]
	async fn grants_and_revokes_admin_rights() {
		let ctx = Context::new(test_name!(), |p| {
			p.admin_roles = vec!["polaris-admins".to_owned()]
		})
		.await;

		ctx.provider.set_user("alice", &["users", "polaris-admins"]);
		assert!(ctx.login().await.unwrap().is_admin);
		assert!(ctx
			.config_manager
			.get_user("alice")
			.await
			.unwrap()
			.is_admin());

		ctx.provider.set_user("alice", &["users"]);
		assert!(!ctx.login().await.unwrap().is_admin);
		assert!(!ctx
			.config_manager
			.get_user("alice")
			.await
			.unwrap()
			.is_admin());
	}

	#[tokio::test]
	async fn restricts_access_to_allowed_roles() {
		let ctx = Context::new(test_name!(), |p| {
			p.allowed_roles = vec!["music".to_owned(), "family".to_owned()]
		})
		.await;

		ctx.provider.set_user("mallory", &["guests"]);
		let result = ctx.login().await;
		assert!(matches!(result, Err(Error::OidcAccessDenied(u)) if u == "mallory"));
		assert!(ctx.config_manager.get_user("mallory").await.is_err());

		ctx.provider.set_user("alice", &["family"]);
		assert_eq!(ctx.login().await.unwrap().username, "alice");
	}

	#[tokio::test]
	async fn supports_custom_claims() {
		let ctx = Context::new(test_name!(), |p| {
			p.username_claim = Some("email".to_owned());
			p.role_claim = Some("realm_access.roles".to_owned());
			p.admin_roles = vec!["admin".to_owned()];
		})
		.await;
		ctx.provider.set_user_claims(json!({
			"sub": "1234",
			"preferred_username": "ignored",
			"email": "alice@example.com",
			"email_verified": true,
			"realm_access": { "roles": ["offline_access", "admin"] },
		}));

		let login = ctx.login().await.unwrap();
		assert_eq!(login.username, "alice@example.com");
		assert!(login.is_admin);
	}

	#[tokio::test]
	async fn reads_roles_from_access_token() {
		// By default, Keycloak only lists roles in its access tokens
		let ctx = Context::new(test_name!(), |p| {
			p.role_claim = Some("realm_access.roles".to_owned());
			p.allowed_roles = vec!["polaris-users".to_owned()];
			p.admin_roles = vec!["polaris-admins".to_owned()];
		})
		.await;
		ctx.provider.set_access_token_claims(json!({
			"preferred_username": "not-alice",
			"realm_access": { "roles": ["polaris-users", "polaris-admins"] },
		}));

		let login = ctx.login().await.unwrap();
		// Claims of the ID token and UserInfo take precedence
		assert_eq!(login.username, "alice");
		assert!(login.is_admin);

		ctx.provider.set_access_token_claims(json!({
			"realm_access": { "roles": ["other"] },
		}));
		assert!(matches!(ctx.login().await, Err(Error::OidcAccessDenied(_))));
	}

	#[tokio::test]
	async fn requires_username_claim() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user_claims(json!({ "sub": "1234" }));
		assert!(matches!(
			ctx.login().await,
			Err(Error::OidcInvalidResponse(_))
		));
	}

	#[tokio::test]
	async fn rejects_unknown_providers_and_states() {
		let ctx = Context::new(test_name!(), |_| ()).await;

		let result = ctx
			.manager
			.begin_login("nope", REDIRECT_URI.to_owned(), None)
			.await;
		assert!(matches!(result, Err(Error::OidcProviderNotFound)));

		let start = ctx
			.manager
			.begin_login("test", REDIRECT_URI.to_owned(), None)
			.await
			.unwrap();
		let code = ctx.provider.authorize(&start.authorization_url);

		let result = ctx
			.manager
			.complete_login("test", "made-up", &code, &start.pending_login)
			.await;
		assert!(matches!(result, Err(Error::OidcLoginExpired)));

		// The sealed sign-in cannot be forged or tampered with
		for pending_login in ["made-up", &start.pending_login[1..]] {
			let result = ctx
				.manager
				.complete_login("test", &start.state, &code, pending_login)
				.await;
			assert!(matches!(result, Err(Error::OidcLoginExpired)));
		}

		// Sign-in attempts are bound to the provider they were started with
		let result = ctx
			.manager
			.complete_login("other", &start.state, &code, &start.pending_login)
			.await;
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
	}

	#[tokio::test]
	async fn logins_cannot_be_replayed() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		let start = ctx
			.manager
			.begin_login("test", REDIRECT_URI.to_owned(), None)
			.await
			.unwrap();
		let code = ctx.provider.authorize(&start.authorization_url);
		ctx.manager
			.complete_login("test", &start.state, &code, &start.pending_login)
			.await
			.unwrap();
		let result = ctx
			.manager
			.complete_login("test", &start.state, &code, &start.pending_login)
			.await;
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
	}

	#[tokio::test]
	async fn rejects_codes_from_other_login_attempts() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		let first = ctx
			.manager
			.begin_login("test", REDIRECT_URI.to_owned(), None)
			.await
			.unwrap();
		let second = ctx
			.manager
			.begin_login("test", REDIRECT_URI.to_owned(), None)
			.await
			.unwrap();
		// PKCE ties each code to the attempt which requested it
		let code = ctx.provider.authorize(&first.authorization_url);
		let result = ctx
			.manager
			.complete_login("test", &second.state, &code, &second.pending_login)
			.await;
		assert!(matches!(result, Err(Error::OidcProviderUnreachable(_))));

		// The state of one attempt does not go with the sealed sign-in of another
		let result = ctx
			.manager
			.complete_login("test", &first.state, &code, &second.pending_login)
			.await;
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
	}

	#[test]
	fn remembers_completed_logins() {
		let mut completed = CompletedLogins::default();
		assert!(completed.insert("a"));
		assert!(completed.insert("b"));
		assert!(!completed.insert("a"));
		assert_eq!(completed.order.len(), 2);
	}

	#[tokio::test]
	async fn rejects_tampered_id_tokens() {
		let overrides = [
			("iss", json!("https://evil.example.com")),
			("aud", json!("another-client")),
			("aud", json!(["another-client", "yet-another-client"])),
			("exp", json!(1_000_000_000)),
			("nonce", json!("replayed")),
			("sub", json!("someone-else")),
		];
		for (claim, value) in overrides {
			let ctx = Context::new(format!("{}-{claim}", test_name!()), |_| ()).await;
			ctx.provider.override_id_token_claim(claim, value);
			let result = ctx.login().await;
			assert!(
				matches!(result, Err(Error::OidcInvalidResponse(_))),
				"{claim}: {result:?}"
			);
			assert!(ctx.config_manager.get_user("alice").await.is_err());
		}

		// Tokens for several clients must name this one as the authorized party
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider
			.override_id_token_claim("aud", json!(["another-client", mock::CLIENT_ID]));
		assert!(matches!(
			ctx.login().await,
			Err(Error::OidcInvalidResponse(_))
		));
		ctx.provider
			.override_id_token_claim("azp", json!("another-client"));
		assert!(matches!(
			ctx.login().await,
			Err(Error::OidcInvalidResponse(_))
		));
		ctx.provider
			.override_id_token_claim("azp", json!(mock::CLIENT_ID));
		assert!(ctx.login().await.is_ok());
	}

	#[tokio::test]
	async fn rejects_issuer_mismatch() {
		let ctx = Context::new(test_name!(), |p| p.issuer = format!("{}/", p.issuer)).await;
		assert!(ctx.login().await.is_ok());

		let ctx = Context::new(test_name!(), |p| {
			p.issuer = p.issuer.replace("127.0.0.1", "localhost")
		})
		.await;
		assert!(matches!(
			ctx.login().await,
			Err(Error::OidcInvalidResponse(_))
		));
	}

	#[tokio::test]
	async fn remembers_where_to_return_to() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		let login_with = async |return_to: Option<&'static str>| {
			let start = ctx
				.manager
				.begin_login("test", REDIRECT_URI.to_owned(), return_to)
				.await
				.unwrap();
			// The location is kept on the server, and is not part of what the provider sees
			assert!(!start.authorization_url.contains("albums"));
			let code = ctx.provider.authorize(&start.authorization_url);
			let login = ctx
				.manager
				.complete_login("test", &start.state, &code, &start.pending_login)
				.await;
			login.unwrap().return_to
		};

		assert_eq!(login_with(None).await, None);
		assert_eq!(
			login_with(Some("/#/albums")).await.as_deref(),
			Some("/#/albums")
		);
		assert_eq!(login_with(Some("https://evil.example.com/")).await, None);
	}

	fn make_code_challenge(code_verifier: &str) -> String {
		URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes()))
	}

	impl Context {
		/// Signs in on behalf of an app, up to the point where the app receives its code.
		async fn app_login(&self, code_verifier: &str) -> String {
			let code_challenge = make_code_challenge(code_verifier);
			let start = self
				.manager
				.begin_app_login("test", REDIRECT_URI.to_owned(), &code_challenge)
				.await
				.unwrap();
			// The challenge is between the app and this server, the provider has its own
			assert!(!start.authorization_url.contains(&code_challenge));
			let code = self.provider.authorize(&start.authorization_url);
			let login = self
				.manager
				.complete_login("test", &start.state, &code, &start.pending_login)
				.await
				.unwrap();
			login.app_code.unwrap()
		}
	}

	#[tokio::test]
	async fn signs_in_apps() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user("alice", &[]);

		// Sign-ins made by the web client do not produce codes
		assert!(ctx.login().await.unwrap().app_code.is_none());

		let code = ctx.app_login("app-secret").await;
		let authorization = ctx.manager.redeem_app_code(&code, "app-secret").unwrap();
		assert_eq!(authorization.username, "alice");
		assert!(!authorization.is_admin);
		let auth = ctx
			.config_manager
			.authenticate(&authorization.token, auth::Scope::PolarisAuth)
			.await
			.unwrap();
		assert_eq!(auth.username, "alice");
	}

	#[tokio::test]
	async fn app_codes_require_the_code_verifier() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user("alice", &[]);

		let code = ctx.app_login("app-secret").await;
		let result = ctx.manager.redeem_app_code(&code, "other-secret");
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
		// A failed attempt uses up the code
		let result = ctx.manager.redeem_app_code(&code, "app-secret");
		assert!(matches!(result, Err(Error::OidcLoginExpired)));

		// Presenting the challenge instead of the secret it was derived from is not enough
		let code = ctx.app_login("app-secret").await;
		let result = ctx
			.manager
			.redeem_app_code(&code, &make_code_challenge("app-secret"));
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
	}

	#[tokio::test]
	async fn app_codes_can_only_be_used_once() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user("alice", &[]);

		let code = ctx.app_login("app-secret").await;
		assert!(ctx.manager.redeem_app_code(&code, "app-secret").is_ok());
		let result = ctx.manager.redeem_app_code(&code, "app-secret");
		assert!(matches!(result, Err(Error::OidcLoginExpired)));

		let result = ctx.manager.redeem_app_code("made-up-code", "app-secret");
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
	}

	#[tokio::test]
	async fn app_codes_expire() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		ctx.provider.set_user("alice", &[]);

		let code = ctx.app_login("app-secret").await;
		{
			let mut app_logins = ctx.manager.app_logins.lock().unwrap();
			let app_login = app_logins.get_mut(&code).unwrap();
			let Some(completed) = Instant::now().checked_sub(APP_CODE_LIFETIME) else {
				// The clock of this machine started too recently to simulate this
				return;
			};
			app_login.completed = completed;
		}
		let result = ctx.manager.redeem_app_code(&code, "app-secret");
		assert!(matches!(result, Err(Error::OidcLoginExpired)));
	}

	#[tokio::test]
	async fn rejects_malformed_code_challenges() {
		let ctx = Context::new(test_name!(), |_| ()).await;
		for code_challenge in ["", "too-short", "not base64url!", &"A".repeat(44)] {
			let result = ctx
				.manager
				.begin_app_login("test", REDIRECT_URI.to_owned(), code_challenge)
				.await;
			assert!(
				matches!(result, Err(Error::OidcInvalidCodeChallenge)),
				"{code_challenge:?}"
			);
		}
	}

	#[tokio::test]
	async fn apps_are_subject_to_access_rules() {
		let ctx = Context::new(test_name!(), |p| {
			p.allowed_roles = vec!["music".to_owned()];
		})
		.await;
		ctx.provider.set_user("mallory", &["other"]);

		let start = ctx
			.manager
			.begin_app_login(
				"test",
				REDIRECT_URI.to_owned(),
				&make_code_challenge("app-secret"),
			)
			.await
			.unwrap();
		let code = ctx.provider.authorize(&start.authorization_url);
		let result = ctx
			.manager
			.complete_login("test", &start.state, &code, &start.pending_login)
			.await;
		assert!(matches!(result, Err(Error::OidcAccessDenied(_))));
		assert!(ctx.manager.app_logins.lock().unwrap().is_empty());
	}

	#[test]
	fn only_returns_to_locations_within_this_server() {
		let accepted = [
			"/",
			"/#/albums",
			"/#/songs/Musik%2Fdire-straits%2F02_money-for-nothing.flac",
			"/#/search?query=a b",
			"/some/path?next=https://example.com",
			"/%2F/example.com",
		];
		for return_to in accepted {
			assert_eq!(
				sanitize_return_to(return_to).as_deref(),
				Some(return_to),
				"{return_to}"
			);
		}

		let rejected = [
			"",
			"#/albums",
			"albums",
			"https://evil.example.com/",
			"http://evil.example.com",
			"//evil.example.com",
			"///evil.example.com",
			"/\\evil.example.com",
			"/\\/evil.example.com",
			"\\\\evil.example.com",
			"/\t/evil.example.com",
			"/\n/evil.example.com",
			"\t//evil.example.com",
			" //evil.example.com",
			"javascript:alert(1)",
			"data:text/html,hello",
			"/#/albums\\..\\evil",
		];
		for return_to in rejected {
			assert_eq!(sanitize_return_to(return_to), None, "{return_to:?}");
		}
		assert_eq!(sanitize_return_to(&format!("/{}", "a".repeat(2000))), None);
	}

	#[test]
	fn looks_up_nested_claims() {
		let claims = json!({
			"groups": ["a", "b"],
			"role": "single",
			"realm_access": { "roles": ["c"] },
			"https://example.com/roles": ["d"],
			"resource_access": { "my.client": { "roles": ["e"] } },
		});
		assert_eq!(read_roles(&claims, "groups"), ["a", "b"]);
		assert_eq!(read_roles(&claims, "role"), ["single"]);
		assert_eq!(read_roles(&claims, "realm_access.roles"), ["c"]);
		assert_eq!(read_roles(&claims, "https://example.com/roles"), ["d"]);
		assert_eq!(
			read_roles(&claims, r"resource_access.my\.client.roles"),
			["e"]
		);
		assert!(read_roles(&claims, "missing").is_empty());
		assert!(read_roles(&claims, "realm_access.missing").is_empty());
	}

	/// Token signed with RS256 by OpenSSL, the algorithm most providers use by default
	const RS256_TOKEN: &str = "eyJhbGciOiJSUzI1NiIsInR5cCI6IkpXVCIsImtpZCI6InJzYS1rZXkifQ.eyJzdWIiOiIxIiwibmFtZSI6IlJTQSB1c2VyIn0.fJ8xthH9Ni_aQ3H2JgYbedurqlHT-ETvcCnnIn9n3ko3fnE_7DC-wNoPU8-74cM15h0E6DxGKyWQXrHGjvIksJ73TiZynidbQPdP-usudHgHLT3ibMCPvbKC-hYZd8w8Fgvc69rezJEmENH-g9rYsKeIEbDx0uM4LNTNgndC4fIXUA8UOadvLLbcRiZjxuThr50-G71K94V6nHoNx1MbWWY1SrB9QecL-pe4fbKQrw5Y47sCy0fI9pPm0k0YircQfNHIa6l5G24SAmp98ok9lsvhaSqENt1VoDgegywrUCgfy5DQ_Kyrf4bBgsHePU9jOztZnl8Ln7AK-q_00qqueA";
	const RS256_MODULUS: &str = "mOnWWUm-U6KH1ZWIHnqVfwYb3z-6KcpyWgViN8seCu25O0bc-evCEh2FIjpXp--XPwOOLQbNTa3V1_KhT--zc47beSSiLnOp2s-sT4LTYSWLgkieA3FJo33TcV-tiAb17fFp3GnO3Pk9rkO8o-ntu2Y3rhLynHWxAvXuPQPTc1CDsB0ENRkwwcgdA8FFsv9gEQMhryFqA9Gd56NiivVXjS08AFSyBLmWa-P8nzi3P2HTjbXxwxsNemgZGtswBKfINMMwMp8x1kcar987Yo1R2rhGj3JcDoIcr5x2UrcIC6qZeg023i-PfElCZHDKbnh0eFg4zxbfLo5N29G8N-GWEw";

	fn rsa_key(kid: &str) -> Jwk {
		Jwk {
			kty: "RSA".to_owned(),
			kid: Some(kid.to_owned()),
			alg: Some("RS256".to_owned()),
			key_use: Some("sig".to_owned()),
			crv: None,
			n: Some(RS256_MODULUS.to_owned()),
			e: Some("AQAB".to_owned()),
			x: None,
			y: None,
		}
	}

	#[test]
	fn verifies_rs256_signatures() {
		let claims = verify_jwt(RS256_TOKEN, &[rsa_key("rsa-key")]).unwrap();
		assert_eq!(claims, json!({ "sub": "1", "name": "RSA user" }));

		// Key published under another ID
		assert!(verify_jwt(RS256_TOKEN, &[rsa_key("other-key")]).is_err());
		// No keys
		assert!(verify_jwt(RS256_TOKEN, &[]).is_err());

		// Tampered claims
		let (header, rest) = RS256_TOKEN.split_once('.').unwrap();
		let (_, signature) = rest.split_once('.').unwrap();
		let claims = URL_SAFE_NO_PAD.encode(r#"{"sub":"admin","name":"RSA user"}"#);
		let tampered = format!("{header}.{claims}.{signature}");
		assert!(verify_jwt(&tampered, &[rsa_key("rsa-key")]).is_err());
	}

	#[test]
	fn rejects_malformed_jwts() {
		let encode = |s: &str| URL_SAFE_NO_PAD.encode(s);
		let keys = [rsa_key("rsa-key")];
		assert!(verify_jwt("not-a-jwt", &keys).is_err());
		assert!(verify_jwt("a.b", &keys).is_err());
		assert!(verify_jwt("a.b.c.d", &keys).is_err());
		let unsigned = format!(
			"{}.{}.",
			encode(r#"{"alg":"none"}"#),
			encode(r#"{"sub":"1"}"#)
		);
		assert!(verify_jwt(&unsigned, &keys).is_err());
	}
}
