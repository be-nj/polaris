# Single sign-on (OpenID Connect)

Polaris can delegate signing in to an OpenID Connect identity provider such as [Authelia](https://www.authelia.com/), [authentik](https://goauthentik.io/) or [Keycloak](https://www.keycloak.org/). Users then sign in to Polaris with the account they already have at the provider, and do not need a Polaris password.

Signing in with a username and password keeps working alongside single sign-on.

## How it works

1. The user opens `https://your-polaris-server/api/oidc/PROVIDER_NAME/start` in their browser. This is a link you can bookmark, or add as an application to the dashboard of your identity provider. The web client included in the [Docker image](DOCKER.md) also shows a button for each provider on its login page.
2. Polaris redirects to the sign-in page of the provider.
3. After signing in, the provider redirects back to Polaris, which opens the web client with the user signed in.

Someone who opens a link to a specific page of the web client while signed out ends up on that page after signing in. Links that start the sign-in directly can do the same with a `return_to` parameter, for example `https://your-polaris-server/api/oidc/PROVIDER_NAME/start?return_to=/%23/albums`. Only locations within the Polaris server are accepted; anything else is ignored.

A Polaris user is created the first time someone signs in. Their name is taken from the provider (the `preferred_username` claim by default). From then on, Polaris recognizes them by the identifier the provider gives them (the `sub` claim), not by name: they remain the same Polaris user if they are renamed at the provider, and someone else taking their old name at the provider does not get access to their account.

If a Polaris user with the same name already exists and was not created through this provider, signing in is refused, since anyone able to choose that name at the provider could otherwise take over the account. See `link_existing_users` below to allow it.

## Configuration

Providers are declared in the Polaris [configuration file](CONFIGURATION.md). They cannot be edited from the web UI.

```toml
# Address browsers use to reach Polaris. This is used to tell the provider where to send users back to.
# Required for single sign-on. It is not derived from requests (eg. the X-Forwarded-Host header),
# since clients can choose these freely.
public_url = "https://polaris.example.com"

[[oidc_providers]]
# Identifies the provider in URLs. May only contain letters, digits, `-` and `_`. Required.
name = "sso"
# Name of the provider as presented to users.
display_name = "Example SSO"
# Address of the provider. Polaris expects to find the provider's discovery document
# at <issuer>/.well-known/openid-configuration. Required.
issuer = "https://auth.example.com"
# Credentials of the client (application) registered at the provider for Polaris.
# `client_id` is required. Omit `client_secret` for public clients.
client_id = "polaris"
client_secret = "a-long-random-secret"
# Scopes to request in addition to `openid` and `profile`.
scopes = ["groups"]
# Claim to read usernames from. Defaults to "preferred_username".
username_claim = "preferred_username"
# Claim to read roles (or groups) from. Defaults to "groups". Claims nested inside another
# claim are written as a path, eg. "realm_access.roles".
role_claim = "groups"
# When set, only users with at least one of these roles are allowed to sign in.
allowed_roles = ["music"]
# When set, users are Polaris administrators if and only if they have one of these roles.
# This is re-evaluated every time they sign in.
admin_roles = ["polaris-admins"]
# How Polaris authenticates to the provider: "client_secret_basic" (default) or "client_secret_post".
token_auth_method = "client_secret_basic"
# Certificate authority (PEM file) to trust when connecting to the provider, for providers
# whose certificate is not issued by a publicly trusted authority.
ca_file = "/etc/polaris/my-ca.pem"
# Let users of this provider sign in as an existing Polaris user of the same name, who was not
# created through this provider. Off by default. Only turn this on if users cannot choose or change
# their username at the provider (no self-registration, usernames set by administrators), since
# anyone who can pick a name there can otherwise take over the Polaris user of that name, including
# administrators. Once linked, a user keeps signing in this way even after turning this off again.
link_existing_users = false
# How long a session obtained through this provider remains valid, in days. Defaults to 30.
# Users then sign in again, which applies changes made at the provider (eg. removed access).
session_lifetime_days = 30
# Allow reaching the provider over plain HTTP. Off by default, since anyone on the network path
# could then impersonate the provider. Providers on the same machine (localhost) are always allowed.
allow_insecure_http = false
```

When `username_claim` is `email`, sign-ins are only accepted when the provider vouches for the address (`email_verified` claim).

When single sign-on is configured, a server without users is not open to everyone for its initial setup: create the first administrator in the configuration file, or let them sign in with one of the `admin_roles`.

At the provider, register a client for Polaris with:

- **Redirect URI**: `https://your-polaris-server/api/oidc/PROVIDER_NAME/callback`, where `PROVIDER_NAME` is the `name` chosen above.
- **Grant type**: authorization code. Polaris uses PKCE (`S256`), which may be set as required.
- **Client type**: confidential (with a secret) is recommended.

## Provider examples

The following setups are covered by the [end-to-end tests](../e2e/README.md) of this repository, which sign in through each of these providers with a real web browser. In all of them, `https://polaris.example.com` stands for the address of your Polaris server.

### Authelia

Tested with Authelia 4.39. In the Authelia configuration, declare a client for Polaris:

```yaml
identity_providers:
  oidc:
    clients:
      - client_id: "polaris"
        client_name: "Polaris"
        # Digest of the client secret, generated with:
        # authelia crypto hash generate pbkdf2 --variant sha512
        client_secret: "$pbkdf2-sha512$..."
        public: false
        authorization_policy: "two_factor"
        require_pkce: true
        pkce_challenge_method: "S256"
        redirect_uris:
          - "https://polaris.example.com/api/oidc/authelia/callback"
        scopes:
          - "openid"
          - "profile"
          - "groups"
        token_endpoint_auth_method: "client_secret_basic"
```

In the Polaris configuration:

```toml
[[oidc_providers]]
name = "authelia"
display_name = "Authelia"
issuer = "https://auth.example.com"
client_id = "polaris"
client_secret = "the-client-secret-in-plain-text"
# Needed for Authelia to tell Polaris which groups users belong to
scopes = ["groups"]
allowed_roles = ["music"]
admin_roles = ["admins"]
```

### authentik

Tested with authentik 2026.8. In the authentik admin interface:

1. Create an **OAuth2/OpenID Provider**: client type _Confidential_, redirect URI `https://polaris.example.com/api/oidc/authentik/callback` (strict matching), and the default scopes (`openid`, `profile`, `email`). Select a **Signing Key** (for example _authentik Self-signed Certificate_): without one, authentik signs tokens with the client secret, which Polaris does not accept. Note its client ID and client secret.
2. Create an **Application** using this provider. Its slug is part of the issuer address below.

In the Polaris configuration:

```toml
[[oidc_providers]]
name = "authentik"
display_name = "authentik"
# The last part of this address is the slug of the application
issuer = "https://authentik.example.com/application/o/polaris/"
client_id = "the-client-id"
client_secret = "the-client-secret"
allowed_roles = ["music"]
admin_roles = ["admins"]
```

authentik includes the groups of users in the `profile` scope, so no additional scope is needed.

### Keycloak

Tested with Keycloak 26.8. In the Keycloak admin console, create a client in your realm: client type _OpenID Connect_, _Client authentication_ on, _Standard flow_ enabled, and `https://polaris.example.com/api/oidc/keycloak/callback` as valid redirect URI. The client secret is on the _Credentials_ tab of the client.

In the Polaris configuration:

```toml
[[oidc_providers]]
name = "keycloak"
display_name = "Keycloak"
issuer = "https://keycloak.example.com/realms/your-realm"
client_id = "polaris"
client_secret = "the-client-secret"
# Realm roles of the user
role_claim = "realm_access.roles"
allowed_roles = ["music"]
admin_roles = ["admins"]
```

This uses realm roles, which Keycloak lists in its access tokens without further configuration. To use groups instead of roles, Keycloak has to be told to include them, with a _Group Membership_ mapper on the client (`groups` as token claim name, _Full group path_ off); the `role_claim` line can then be removed. This variant is not covered by the tests.

## Mobile apps

Apps can sign users in through the same providers, without any additional configuration at the provider. The Android app in [be-nj/polaris-android](https://github.com/be-nj/polaris-android), a fork of the official app, shows a button for each provider on its login screen; other apps need to implement the steps below. Users signing in this way do not need a Polaris password.

Web pages cannot hand a session over to an app, so signing in works a little differently than for the web client:

1. The app makes up a random secret (the _code verifier_, for example 32 random bytes encoded as base64url) and computes its _code challenge_: the SHA-256 hash of the secret, encoded as base64url without padding.
2. The app opens `https://your-polaris-server/api/oidc/PROVIDER_NAME/start?code_challenge=CODE_CHALLENGE` in the web browser of the device (on Android, a Custom Tab or Auth Tab). Provider names are listed by `/api/oidc/providers`.
3. The user signs in. Polaris then shows a page asking the user to confirm, with a button opening the link `polaris://sso?code=CODE`, which the app must be registered to handle. The page never opens the app on its own: any app can register to handle `polaris://` links and start a sign-in, and this way a sign-in cannot complete without the user noticing, even when they were already signed in at the provider.
4. The app sends `{"code": "CODE", "code_verifier": "CODE_VERIFIER"}` to `POST /api/oidc/token`, and receives the same response as from `/api/auth`: the name of the user and their authentication token.

Codes are valid for five minutes and can only be used once. A code is worthless without the code verifier, which never leaves the app: another app which gets hold of the link cannot sign in with it. This is the same principle as [PKCE](https://datatracker.ietf.org/doc/html/rfc7636).

## Security considerations

- **Users are matched by their identifier at the provider** (`sub` claim), never by name alone, unless `link_existing_users` is turned on for a provider (see above).
- **Use HTTPS**, both for Polaris and for the provider. Providers reached over plain HTTP are refused unless `allow_insecure_http` is set. The signatures of the tokens issued by the provider are verified against its published keys; unsigned tokens and tokens signed with a shared secret are rejected.
- Users created through single sign-on are given a random password that is never disclosed. They can only sign in through the provider, unless an administrator sets a password for them. This also means they cannot use [Subsonic clients](SUBSONIC.md) with a password.
- Removing someone's account at the provider prevents new sign-ins, and their existing Polaris sessions end after `session_lifetime_days`. To revoke access immediately, delete the Polaris user or change their password.

## Troubleshooting

The page shown after a failed sign-in is deliberately short on details. The Polaris log contains the reason, including the response of the provider when it rejects a request.

- _"redirect URI mismatch"_ errors at the provider usually mean that `public_url` does not match the address registered at the provider.
- _"`public_url` must be set"_: single sign-on requires it, see above.
- _"A user with your name already exists on this server, but is not linked to your single sign-on account"_: see `link_existing_users` above. After upgrading from a version which matched users by name, users created through single sign-on before the upgrade are not linked yet. Turn on `link_existing_users` until they have all signed in once, then turn it off again. Alternatively, link a single user by hand: the log line for the refused sign-in names the provider and the `subject` of the account, which can be added to the user in the configuration file:

  ```toml
  [[users]]
  name = "alice"
  # ...
  [[users.oidc_identities]]
  provider = "keycloak"
  subject = "the-subject-from-the-log"
  ```
- _"The `preferred_username` claim is missing"_ in the log lists the claims the provider did send. Pick one of them as `username_claim`, or configure the provider to release the missing claim.
- If `allowed_roles` or `admin_roles` do not seem to apply, the log line for the rejected sign-in shows the roles Polaris found in `role_claim`. Many providers only send groups when an additional scope (often `groups`) is requested.
