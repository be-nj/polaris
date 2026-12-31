# Scrobbling

Polaris can report the songs each user plays to a server which keeps track of them, and which speaks the [ListenBrainz](https://listenbrainz.org/) protocol. This can be a self-hosted one, or ListenBrainz itself.

## Setup

1. An administrator adds the address of the server to the [configuration file](CONFIGURATION.md):

   ```toml
   listenbrainz_url = "https://listenbrainz.example.com"
   ```

   Use `https://api.listenbrainz.org` for ListenBrainz. Polaris adds `/1/submit-listens` and `/1/validate-token` to this address, and must be able to reach both without going through a login page.
2. Each user who wants their songs reported creates a key (also called user token) on that server, and enters it in the web client under Settings, Preferences, Listening history.

Nothing is reported for users who have not entered a key. Keys are stored in the configuration file and are never sent back to clients.

## What is reported

- The song being played, when it starts or resumes.
- Songs which were listened to. In the web client, a song counts once it has been playing for half its duration or for 4 minutes, whichever comes first. Skipping ahead does not count as listening. Other clients decide for themselves.

Reports contain the title, artists, album and duration of the song. Songs without a title or an artist are not reported.

## When the server cannot be reached

Listens are kept in the data directory until the server has accepted them, including when Polaris restarts. Polaris tries again after one minute, then less and less often, up to every 30 minutes, and whenever another song has been listened to. The web client likewise keeps listens while it cannot reach Polaris.

When the server no longer accepts the key of a user, their settings ask for a new one. Disconnecting deletes the key along with the listens which were not sent yet.

## Clients

- The web client in the Docker image.
- [Subsonic clients](SUBSONIC.md) which scrobble. They use the key of the user who is signed in.
- Other clients can use the `/api/listens` and `/api/now_playing` endpoints.
