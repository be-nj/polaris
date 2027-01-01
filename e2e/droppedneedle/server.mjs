// Stands in for a DroppedNeedle server. Tests decide which albums exist and what becomes of
// the requests for them, through the addresses starting with /control/.
import { randomUUID } from "node:crypto";
import { mkdir, readFile, writeFile } from "node:fs/promises";
import { createServer } from "node:http";

const KEY = "e2e-droppedneedle-key";
const SONG = "/music/small-collection/Khemmis/Hunted/02 - Candlelight.mp3";
const COVER = "/music/small-collection/Tobokegao/Picnic/Folder.png";
const ACTIVE = ["pending", "queued", "downloading", "awaiting_approval"];

const albums = new Map();
const requests = new Map();

/** Returns a song of the test collection with other tags */
async function makeSong(tags) {
	const original = await readFile(SONG);
	const readSize = (offset) => original.subarray(offset, offset + 4).reduce((size, byte) => size * 128 + byte, 0);
	const audio = original.subarray(0, 3).toString() === "ID3" ? original.subarray(10 + readSize(6)) : original;
	const makeSize = (size) => Buffer.from([21, 14, 7, 0].map((shift) => (size >> shift) & 127));
	const frames = Buffer.concat(
		Object.entries(tags).map(([name, value]) => {
			const content = Buffer.from(`\x03${value}`);
			return Buffer.concat([Buffer.from(name), makeSize(content.length), Buffer.from([0, 0]), content]);
		}),
	);
	return Buffer.concat([Buffer.from("ID3\x04\x00\x00"), makeSize(frames.length), frames, audio]);
}

async function download(album) {
	const directory = `/downloads/${album.id}`;
	await mkdir(directory, { recursive: true });
	for (const [index, title] of album.songs.entries()) {
		const tags = {
			TIT2: title,
			TPE1: album.artist,
			TPE2: album.artist,
			TALB: album.title,
			TRCK: `${index + 1}`,
			TDRC: `${album.year}`,
		};
		await writeFile(`${directory}/${index + 1}.mp3`, await makeSong(tags));
	}
}

createServer(async (request, response) => {
	const answer = (status, body) => {
		response.writeHead(status, { "Content-Type": "application/json" });
		response.end(JSON.stringify(body));
	};
	let text = "";
	for await (const chunk of request) {
		text += chunk;
	}
	const body = text ? JSON.parse(text) : {};
	const url = new URL(request.url, "http://localhost");
	const id = url.pathname.match(/[0-9a-f-]{36}/)?.[0];
	const album = albums.get(id);
	const route = `${request.method} ${url.pathname.replace(id, "{id}").replace("/api/v3", "")}`;

	// Artists have the same ID as their only album
	switch (route) {
		case "GET /health":
			return answer(200, {});
		case "POST /control/albums": {
			const id = randomUUID();
			albums.set(id, { id, ...body });
			return answer(200, { id });
		}
		case "PATCH /control/requests/{id}":
			Object.assign(requests.get(id), body);
			return answer(200, {});
		case "POST /control/requests/{id}/download":
			await download(album);
			Object.assign(requests.get(id), { status: "imported", task_state: null });
			return answer(200, {});
		case "GET /control/requests/{id}":
			return answer(200, requests.get(id) ?? null);
	}

	if (request.headers["x-api-key"] !== KEY) {
		return answer(401, {});
	}
	const list = (isListed) => answer(200, { items: [...requests.values()].filter((r) => isListed(r.status)) });
	switch (route) {
		case "GET /search": {
			const query = url.searchParams.get("q").toLowerCase();
			const matches = [...albums.values()].filter((a) => `${a.artist} ${a.title}`.toLowerCase().includes(query));
			return answer(200, {
				artists: matches.map((a) => ({ musicbrainz_id: a.id, title: a.artist, score: 90 })),
				albums: matches.map((a) => ({
					musicbrainz_id: a.id,
					title: a.title,
					artist: a.artist,
					year: a.year,
					type_info: "Album",
					score: 90,
				})),
			});
		}
		case "GET /artists/{id}/releases":
			return answer(200, { albums: [{ id, title: album.title, year: album.year }], eps: [] });
		case "GET /albums/{id}/basic":
			return album
				? answer(200, { title: album.title, artist_name: album.artist, year: album.year })
				: answer(404, {});
		case "GET /albums/{id}/tracks":
			return answer(200, {
				tracks: album.songs.map((title, index) => ({
					disc_number: 1,
					position: index + 1,
					title,
					length: 200_000,
				})),
			});
		case "GET /covers/release-group/{id}":
			response.writeHead(200, { "Content-Type": "image/png" });
			return response.end(await readFile(COVER));
		case "POST /requests/albums":
			requests.set(body.musicbrainz_id, {
				musicbrainz_id: body.musicbrainz_id,
				request_kind: "album",
				status: "pending",
				task_state: "searching",
			});
			return answer(202, { success: true });
		case "GET /requests/active":
			return list((status) => ACTIVE.includes(status));
		case "GET /requests/history":
			return list((status) => !ACTIVE.includes(status));
		case "DELETE /requests/active/{id}":
			requests.get(id).status = "cancelled";
			return answer(200, { success: true });
	}
	return answer(404, {});
}).listen(8688, "0.0.0.0");
