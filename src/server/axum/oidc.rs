//! Endpoints for signing in through OpenID Connect identity providers.
//!
//! A sign-in is a round trip made by the browser of the user: `start` sends it to the
//! identity provider, which sends it back to `callback`. The callback responds with a page
//! which hands the resulting session over to the web client.
//!
//! Apps cannot be handed a session by a web page. When a sign-in is started with a
//! `code_challenge`, the callback page opens a `polaris://sso?code=…` link instead, which
//! the app is registered to handle. The app then exchanges the code for its session with
//! the `token` endpoint, proving it started the sign-in by presenting the secret behind the
//! challenge.

use axum::{
	extract::{Path, Query, State},
	response::{Html, IntoResponse, Response},
	Json,
};
use http::{header, HeaderMap, HeaderValue, StatusCode};
use log::error;
use serde::Deserialize;
use serde_json::json;
use utoipa_axum::{router::OpenApiRouter, routes};

use crate::{
	app::{self, oidc, App},
	server::{dto, error::APIError},
};

const STATE_COOKIE: &str = "polaris_oidc_state";
const STATE_COOKIE_LIFETIME_SECONDS: u32 = 600;
/// Link apps register to handle, which ends single sign-ons made on their behalf
const APP_LINK: &str = "polaris://sso";

pub fn router() -> OpenApiRouter<App> {
	OpenApiRouter::new()
		.routes(routes!(get_providers))
		.routes(routes!(get_start))
		.routes(routes!(get_callback))
		.routes(routes!(post_token))
}

fn login_path(provider_name: &str) -> String {
	format!("/api/oidc/{provider_name}/start")
}

/// Address this server is reached at by browsers, as specified in the server configuration.
///
/// This is deliberately not derived from the request (`Host`, `X-Forwarded-Host`, etc.):
/// these headers are chosen by clients, which could otherwise make the identity provider
/// send sign-in codes to a server of their choosing.
async fn get_public_url(app: &App) -> Result<String, app::Error> {
	app.config_manager
		.get_public_url()
		.await
		.map(|url| url.trim_end_matches('/').to_owned())
		.ok_or(app::Error::OidcPublicUrlMissing)
}

fn make_state_cookie(value: &str, max_age: u32, is_secure: bool) -> HeaderValue {
	let secure = if is_secure { "; Secure" } else { "" };
	let cookie = format!(
		"{STATE_COOKIE}={value}; Path=/api/oidc; Max-Age={max_age}; HttpOnly; SameSite=Lax{secure}"
	);
	HeaderValue::from_str(&cookie).unwrap_or_else(|_| HeaderValue::from_static(""))
}

fn read_state_cookie(headers: &HeaderMap) -> Option<&str> {
	headers
		.get_all(header::COOKIE)
		.iter()
		.filter_map(|value| value.to_str().ok())
		.flat_map(|value| value.split(';'))
		.filter_map(|cookie| cookie.trim().split_once('='))
		.find(|(name, _)| *name == STATE_COOKIE)
		.map(|(_, value)| value)
}

#[utoipa::path(
	get,
	path = "/oidc/providers",
	tag = "User Management",
	description = "Lists the single sign-on providers users can sign in with, as an alternative to the `/auth` endpoint.",
	responses(
		(status = 200, body = Vec<dto::OidcProvider>),
	),
)]
async fn get_providers(State(app): State<App>) -> Json<Vec<dto::OidcProvider>> {
	let providers = app
		.config_manager
		.get_oidc_providers()
		.await
		.into_iter()
		.map(|p| dto::OidcProvider {
			login_url: login_path(&p.name),
			display_name: p.display_name.unwrap_or_else(|| p.name.clone()),
			name: p.name,
		})
		.collect();
	Json(providers)
}

#[derive(Deserialize)]
struct StartParameters {
	return_to: Option<String>,
	code_challenge: Option<String>,
}

#[utoipa::path(
	get,
	path = "/oidc/{provider}/start",
	tag = "User Management",
	description = "Starts signing in with a single sign-on provider.\n\nThis endpoint is meant to be navigated to by a web browser. It redirects to the sign-in page of the provider, which eventually redirects to the `callback` endpoint.\n\nApps sign in by opening this location in the web browser of the device with a `code_challenge`. Once the user has signed in, the browser opens the link `polaris://sso?code=CODE`, which the app must be registered to handle. The app obtains its session by sending this code to the `token` endpoint.",
	params(
		("provider", example = "authelia"),
		("return_to" = Option<String>, Query, description = "Where to send the user once signed in, instead of the start page of the web client. Must be a path within this server (starting with a single `/`, for example `/#/albums`); anything else is ignored."),
		("code_challenge" = Option<String>, Query, description = "For apps. SHA-256 hash of a random secret made up by the app (the code verifier), encoded as base64url without padding."),
	),
	responses(
		(status = 303, description = "Redirection to the sign-in page of the provider"),
		(status = 400, description = "Invalid code challenge"),
		(status = 404, description = "Unknown provider"),
		(status = 502, description = "The provider could not be reached"),
	),
)]
async fn get_start(
	State(app): State<App>,
	Path(provider): Path<String>,
	Query(parameters): Query<StartParameters>,
) -> Result<Response, APIError> {
	let is_known_provider = app
		.config_manager
		.get_oidc_providers()
		.await
		.iter()
		.any(|p| p.name == provider);
	if !is_known_provider {
		return Err(APIError::OidcProviderNotFound);
	}
	let public_url = match get_public_url(&app).await {
		Ok(url) => url,
		Err(e) => {
			error!("Could not start OpenID Connect sign-in with `{provider}`: {e}");
			return Err(e.into());
		}
	};
	let redirect_uri = format!("{public_url}/api/oidc/{provider}/callback");

	let start = match &parameters.code_challenge {
		Some(code_challenge) => {
			app.oidc_manager
				.begin_app_login(&provider, redirect_uri, code_challenge)
				.await
		}
		None => {
			let return_to = parameters.return_to.as_deref();
			app.oidc_manager
				.begin_login(&provider, redirect_uri, return_to)
				.await
		}
	};
	let start = match start {
		Ok(start) => start,
		Err(e) => {
			error!("Could not start OpenID Connect sign-in with `{provider}`: {e}");
			return Err(e.into());
		}
	};

	let location = HeaderValue::from_str(&start.authorization_url)
		.map_err(|_| APIError::OidcProviderFailure)?;
	// The browser keeps the sign-in in progress until it comes back (see `complete_login`)
	let cookie = make_state_cookie(
		&start.pending_login,
		STATE_COOKIE_LIFETIME_SECONDS,
		public_url.starts_with("https://"),
	);

	Ok((
		StatusCode::SEE_OTHER,
		[
			(header::LOCATION, location),
			(header::SET_COOKIE, cookie),
			(header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
		],
	)
		.into_response())
}

#[derive(Deserialize)]
struct CallbackParameters {
	code: Option<String>,
	state: Option<String>,
	error: Option<String>,
	error_description: Option<String>,
}

#[utoipa::path(
	get,
	path = "/oidc/{provider}/callback",
	tag = "User Management",
	description = "Completes signing in with a single sign-on provider.\n\nThis is where providers send users back to after they have signed in, and must be registered with the provider as the redirect URI (`https://your-polaris-server/api/oidc/PROVIDER/callback`). The response is a web page which opens the Polaris web client, signed in. When the sign-in was started by an app, the page opens the app instead.",
	params(
		("provider", example = "authelia"),
		("code" = Option<String>, Query, description = "Authorization code issued by the provider"),
		("state" = Option<String>, Query, description = "Identifies the sign-in attempt"),
	),
	responses(
		(status = 200, content_type = "text/html", description = "Page which opens the web client"),
		(status = 400, content_type = "text/html", description = "The sign-in attempt is invalid or has expired"),
		(status = 403, content_type = "text/html", description = "The user is not allowed to use this server"),
		(status = 502, content_type = "text/html", description = "The provider could not be reached"),
	),
)]
async fn get_callback(
	State(app): State<App>,
	Path(provider): Path<String>,
	Query(parameters): Query<CallbackParameters>,
	headers: HeaderMap,
) -> Response {
	let result = complete_login(&app, &provider, parameters, &headers).await;
	let public_url = get_public_url(&app).await.unwrap_or_default();
	let server = public_url
		.split_once("://")
		.map(|(_, host)| host)
		.unwrap_or(&public_url);
	let mut response = match result {
		Ok(login) => login_page(&login, server),
		Err(e) => error_page(e),
	};

	let is_secure = public_url.starts_with("https://");
	let headers = response.headers_mut();
	headers.insert(header::SET_COOKIE, make_state_cookie("", 0, is_secure));
	headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
	headers.insert(
		header::REFERRER_POLICY,
		HeaderValue::from_static("no-referrer"),
	);
	response
}

async fn complete_login(
	app: &App,
	provider: &str,
	parameters: CallbackParameters,
	headers: &HeaderMap,
) -> Result<oidc::Login, APIError> {
	if let Some(provider_error) = parameters.error {
		let description = parameters.error_description.unwrap_or_default();
		error!(
			"OpenID Connect provider `{provider}` refused sign-in: {provider_error} {description}"
		);
		return Err(APIError::OidcProviderFailure);
	}

	let (Some(code), Some(state)) = (parameters.code, parameters.state) else {
		return Err(APIError::OidcLoginExpired);
	};

	// The sign-in in progress is kept in a cookie, which also ties it to the browser which
	// started it. Without it, an attacker could trick someone into completing a sign-in the
	// attacker started (login CSRF).
	let Some(pending_login) = read_state_cookie(headers) else {
		return Err(APIError::OidcLoginExpired);
	};

	match app
		.oidc_manager
		.complete_login(provider, &state, &code, pending_login)
		.await
	{
		Ok(login) => Ok(login),
		Err(e) => {
			match &e {
				app::Error::OidcLoginExpired
				| app::Error::OidcAccessDenied(_)
				| app::Error::OidcAccountNotLinked(_) => (),
				e => error!("OpenID Connect sign-in with `{provider}` failed: {e}"),
			}
			Err(e.into())
		}
	}
}

fn escape_html(text: &str) -> String {
	text.replace('&', "&amp;")
		.replace('<', "&lt;")
		.replace('>', "&gt;")
		.replace('"', "&quot;")
}

fn page(title: &str, body: &str) -> Html<String> {
	Html(format!(
		r#"<!DOCTYPE html>
<html lang="en">
<head>
<meta charset="utf-8">
<meta name="viewport" content="width=device-width, initial-scale=1">
<title>{title}</title>
<style>
body {{ font-family: system-ui, sans-serif; max-width: 32rem; margin: 20vh auto 0; padding: 0 1rem; text-align: center; color: #222; background: #fafafa; }}
a.button {{ display: inline-block; padding: 0.75rem 1.5rem; border-radius: 0.5rem; background: #2563eb; color: #fff; text-decoration: none; font-weight: 600; }}
@media (prefers-color-scheme: dark) {{ body {{ color: #eee; background: #18181b; }} a {{ color: #8ab4f8; }} a.button {{ color: #fff; }} }}
</style>
</head>
<body>
{body}
</body>
</html>
"#
	))
}

#[utoipa::path(
	post,
	path = "/oidc/token",
	tag = "User Management",
	description = "Completes a single sign-on made on behalf of an app, by exchanging the code the app received for its session. Codes can only be used once and expire after a few minutes.",
	request_body = dto::OidcCodeExchange,
	responses(
		(status = 200, body = dto::Authorization),
		(status = 400, description = "The code is invalid, expired or was already used, or the code verifier does not match"),
	),
)]
async fn post_token(
	State(app): State<App>,
	Json(exchange): Json<dto::OidcCodeExchange>,
) -> Result<Response, APIError> {
	let authorization = app
		.oidc_manager
		.redeem_app_code(&exchange.code, &exchange.code_verifier)?;
	let authorization = dto::Authorization {
		username: authorization.username,
		token: authorization.token.0,
		is_admin: authorization.is_admin,
	};
	Ok((
		[(header::CACHE_CONTROL, HeaderValue::from_static("no-store"))],
		Json(authorization),
	)
		.into_response())
}

/// Page which stores the session where the Polaris web client expects to find it, then
/// opens the web client. For sign-ins made on behalf of an app, the page opens the app.
fn login_page(login: &oidc::Login, server: &str) -> Response {
	match &login.app_code {
		Some(code) => app_login_page_html(&login.username, code, server).into_response(),
		None => login_page_html(login).into_response(),
	}
}

/// Page which hands a sign-in over to the app which started it.
///
/// The user has to confirm by pressing a button: the page never opens the app on its own.
/// Any app can register to handle `polaris://` links and start a sign-in. When the user is
/// already signed in at the provider, nothing else would stop such an app from silently
/// obtaining a session. The page names the server and the account, so that users notice
/// sign-ins they did not ask for.
fn app_login_page_html(username: &str, code: &str, server: &str) -> Html<String> {
	let query = form_urlencoded::Serializer::new(String::new())
		.append_pair("code", code)
		.finish();
	let link = escape_html(&format!("{APP_LINK}?{query}"));
	let username = escape_html(username);
	let server = escape_html(server);
	let body = format!(
		r#"<h1>Sign in to the Polaris app?</h1>
<p>An app on this device asks to use the music server <strong>{server}</strong> as <strong>{username}</strong>.</p>
<p><a id="open-app" class="button" href="{link}">Continue in Polaris</a></p>
<p><small>If you did not just sign in from the Polaris app, close this page.</small></p>"#
	);
	page("Polaris", &body)
}

fn login_page_html(login: &oidc::Login) -> Html<String> {
	let session = json!({
		"name": login.username,
		"authToken": login.token.0,
		"isAdmin": login.is_admin,
	});
	let return_to = json!(login.return_to.as_deref().unwrap_or("/"));
	// Prevents the embedded data from being interpreted as markup
	let embed = |value: serde_json::Value| {
		value
			.to_string()
			.replace('<', "\\u003c")
			.replace('>', "\\u003e")
			.replace('&', "\\u0026")
	};
	let session = embed(session);
	let return_to = embed(return_to);

	let body = format!(
		r#"<p>Signing in…</p>
<noscript><p>JavaScript is required to complete signing in.</p></noscript>
<script>
localStorage.setItem("current_user", JSON.stringify({session}));
window.location.replace({return_to});
</script>"#
	);
	page("Polaris", &body)
}

fn error_page(error: APIError) -> Response {
	let message = escape_html(&error.to_string());
	let status = error.into_response().status();
	let body = format!(
		r#"<h1>Could not sign in</h1>
<p>{message}</p>
<p><a href="/">Back to Polaris</a></p>"#
	);
	(status, page("Polaris - Could not sign in", &body)).into_response()
}

#[cfg(test)]
mod test {
	use super::*;

	#[test]
	fn reads_state_cookie() {
		let mut headers = HeaderMap::new();
		assert_eq!(read_state_cookie(&headers), None);
		headers.append(header::COOKIE, "theme=dark".parse().unwrap());
		assert_eq!(read_state_cookie(&headers), None);
		headers.append(
			header::COOKIE,
			"a=b; polaris_oidc_state=abc-123; c=d".parse().unwrap(),
		);
		assert_eq!(read_state_cookie(&headers), Some("abc-123"));
	}

	#[test]
	fn login_page_cannot_be_broken_out_of() {
		let login = oidc::Login {
			username: "</script><script>alert(1)</script>".to_owned(),
			token: app::auth::Token("token".to_owned()),
			is_admin: false,
			return_to: Some("/#/songs/</script><script>alert(2)</script>".to_owned()),
			app_code: None,
		};
		let Html(html) = login_page_html(&login);
		assert_eq!(html.matches("<script>").count(), 1);
		assert_eq!(html.matches("</script>").count(), 1);
		assert!(html.contains(r#""name":"\u003c/script\u003e\u003cscript\u003ealert(1)"#));
		assert!(html.contains(
			r#"window.location.replace("/#/songs/\u003c/script\u003e\u003cscript\u003ealert(2)"#
		));
	}

	#[test]
	fn app_login_page_cannot_be_broken_out_of() {
		let Html(html) = app_login_page_html(
			"<script>alert(1)</script>",
			"\"><script>alert(2)</script>",
			"<script>alert(3)</script>",
		);
		assert_eq!(html.matches("<script>").count(), 0);
		assert!(html.contains("as <strong>&lt;script&gt;alert(1)&lt;/script&gt;</strong>"));
		assert!(html.contains("<strong>&lt;script&gt;alert(3)&lt;/script&gt;</strong>"));
		assert!(html.contains(r#"href="polaris://sso?code=%22%3E%3Cscript%3E"#));
	}
}
