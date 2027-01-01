# Album requests

Users can look for albums which are not in the collection, and have them added to it. Polaris does not download anything itself: it passes requests on to a [DroppedNeedle](https://github.com/DroppedNeedle/DroppedNeedle) server, follows their progress, and scans the collection once an album has arrived.

## Setup

1. DroppedNeedle has to store music in a directory which is part of the Polaris collection (one of its `mount_dirs`).
2. In DroppedNeedle, an administrator creates an API key under Settings, API Keys.
3. Add the address of DroppedNeedle and the key to the [configuration file](CONFIGURATION.md) of Polaris:

   ```toml
   droppedneedle_url = "https://droppedneedle.example.com"
   droppedneedle_key = "dnk_..."
   ```

   Polaris must be able to reach this address without going through a login page. It adds `/api/v3` to it.

Without both settings, nothing of this is visible to users. The key gives full access to DroppedNeedle and is never sent to clients. This was tested with DroppedNeedle 3.5.0.

## Who can request albums

Every user of the Polaris server. They only see their own requests. To DroppedNeedle, all requests come from the owner of the key.

When two users have requested the same album, its download continues until both have cancelled.

## Searching

The search page of the web client shows albums which are not in the collection below the songs which are. Searching for the name of an artist shows all of their albums and EPs, searching for anything else shows the albums which match best. Queries using the search syntax (such as `artist = "..."`) only look at the collection.

What users type into the search page is sent to DroppedNeedle, which looks it up in MusicBrainz.

Albums count as being in the collection when their artist and title match, regardless of case, punctuation and additions such as "(Deluxe Edition)".

## What can happen to a request

| Status | Meaning |
| --- | --- |
| `searching` | DroppedNeedle is looking for a download. |
| `waiting` | The download cannot start yet, for example because others are ahead of it. |
| `needs_review` | DroppedNeedle is not sure it found the right album. An administrator has to decide there. |
| `downloading` | The download is in progress. |
| `adding` | The download is complete, and the album is being added to the collection. |
| `available` | The album is in the collection. |
| `incomplete` | Some songs of the album could not be downloaded. |
| `failed` | No download was found, or it was stopped. Users can try again. |

Removing a request from the list does not delete music.

## Clients

- The web client in the Docker image.
- Other clients can use the `/api/catalog` and `/api/album_requests` endpoints.
