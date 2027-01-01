# End-to-end tests

These tests exercise Polaris the way it is actually used: the Docker image runs next to real third-party services, and is driven by a real web browser and a third-party Subsonic client library.

| Tests | What they cover |
| --- | --- |
| `tests/sso.spec.ts` | Single sign-on with [Keycloak](https://www.keycloak.org/), [Authelia](https://www.authelia.com/) and [authentik](https://goauthentik.io/): signing in from the login page of the web client, administrator rights driven by groups, rejection of users without an allowed group, returning to the page that was requested before signing in, refusing to redirect to other websites, and signing in on behalf of an app (including codes that are replayed or redeemed without the secret of the app). |
| `tests/subsonic.spec.ts` | The Subsonic API, through the [`subsonic-api`](https://www.npmjs.com/package/subsonic-api) client library: authentication, browsing, search, streaming, cover art, bitrate limits and playlists. |
| `tests/transcoding.spec.ts` | Transcoding with the FFmpeg bundled in the image, including seeking in transcoded songs. |
| `tests/web.spec.ts` | Signing in to the web client with a password, including returning to the page that was requested before signing in. Pictures of artists. |
| `tests/loudness.spec.ts` | Measuring the loudness of songs, and the web client using it to play songs at a similar volume. |
| `tests/scrobbling.spec.ts` | Reporting what users listen to: entering a key in the settings, which songs count, and catching up after the Polaris server could not be reached. The ListenBrainz server is a stand-in (`listenbrainz/server.mjs`). |
| `tests/album-requests.spec.ts` | Searching for albums which are not in the collection, having them downloaded into it and playing them, on desktop and phone layouts. The DroppedNeedle server is a stand-in (`droppedneedle/server.mjs`). |
| `tests/mobile.spec.ts` | The layout of the web client for phones: the navigation bar and its menu, playing an album by tapping a song, the menu of a song, reordering the queue and seeking by touch, deleting a playlist, phones held sideways, and signing out. |

## Running the tests

Requirements: Docker (with Compose), Node.js 22 or newer, `openssl` and `curl`.

```bash
cd e2e
npx playwright install chromium   # only needed once
./run.sh
```

`run.sh` builds the Polaris image from the source code, starts all services, waits for them to be ready, runs the tests and stops the services. Arguments are passed on to [`playwright test`](https://playwright.dev/docs/test-cli), for example `./run.sh tests/sso.spec.ts` or `./run.sh --ui`.

| Environment variable | Effect |
| --- | --- |
| `POLARIS_IMAGE` | Test this image (eg. `ghcr.io/be-nj/polaris:latest`) instead of building one. |
| `E2E_PROVIDERS` | Comma-separated list of identity providers to test (`keycloak`, `authelia`, `authentik`). Defaults to all of them. |
| `E2E_KEEP=1` | Leave the services running after the tests, to inspect them or to re-run tests with `npx playwright test`. Stop them with `docker compose down --volumes`. |

The services use ports `5050`, `8080`, `8100`, `8688`, `9000` and `9091` of the machine running the tests.

## How it fits together

- `docker-compose.yml` declares the services. Inside the Docker network they are known as `polaris.test`, `listenbrainz.test`, `droppedneedle.test`, `keycloak.test`, `authelia.test` and `authentik.test`; these names are part of the URLs the services hand out (issuers, redirections).
- The browser run by the tests resolves `*.test` to the local machine (see `playwright.config.ts`), where the services publish their ports. This way the browser, Polaris and the identity providers all agree on the same URLs, without any change to the `hosts` file.
- `setup.sh` creates the `runtime` folder: a copy of `polaris.toml` (Polaris modifies its configuration file), a throwaway certificate authority, the certificate Authelia serves HTTPS with and the key it signs tokens with.
- Every identity provider has the same three users, whose passwords are `<username>-password`: `alice` (member of `polaris-users` and `polaris-admins`), `bob` (member of `polaris-users`) and `mallory` (no group). Polaris only lets members of `polaris-users` in, and makes members of `polaris-admins` administrators.

All secrets in this folder are throwaway values that only exist for these tests.
