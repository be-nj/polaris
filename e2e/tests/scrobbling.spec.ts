import { test, expect, type APIRequestContext, type Page } from "@playwright/test";

import { LOCAL_ADMIN, LOCAL_USER, POLARIS_URL, authorization, login } from "./support/polaris";

const LISTENBRAINZ_URL = "http://127.0.0.1:8100";
const ALBUM_PAGE = "/#/albums/Tobokegao/Picnic";
const FIRST_SONG = "ピクニック (Picnic)";

interface Submission {
	listen_type: "playing_now" | "single" | "import";
	payload: { listened_at?: number; track_metadata: { artist_name: string; track_name: string } }[];
}

async function received(request: APIRequestContext, key: string) {
	const response = await request.get(`${LISTENBRAINZ_URL}/received/${key}`);
	const submissions: Submission[] = await response.json();
	const titles = (isPlaying: boolean) =>
		submissions
			.filter((s) => (s.listen_type === "playing_now") === isPlaying)
			.flatMap((s) => s.payload.map((l) => l.track_metadata.track_name));
	return { playing: titles(true), listens: titles(false) };
}

async function signIn(page: Page, user: { name: string; password: string }, destination: string) {
	await page.goto(destination);
	await page.getByLabel("username").fill(user.name);
	await page.getByLabel("password").fill(user.password);
	await page.getByTestId("submit-login").click();
}

// These tests share the settings of a user
test.describe.configure({ mode: "serial" });

/** A key which was not used before, including by an earlier attempt at the same test */
const makeKey = () => `valid-${crypto.randomUUID()}`;

test.beforeEach(async ({ request }) => {
	for (const user of [LOCAL_USER, LOCAL_ADMIN]) {
		const headers = authorization(await login(request, user));
		await request.delete(`${POLARIS_URL}/api/scrobbling`, { headers });
	}
});

test("connects and disconnects in the settings", async ({ page }) => {
	await signIn(page, LOCAL_USER, "/#/settings/preferences");
	const section = page.getByTestId("scrobbling");
	const key = section.getByLabel("Key from listenbrainz.test:8100");

	await key.fill("wrong");
	await section.getByTestId("connect-scrobbling").click();
	await expect(section.getByText("This key is not valid.")).toBeVisible();

	await key.fill(makeKey());
	await section.getByTestId("connect-scrobbling").click();
	await expect(section.getByText("Songs you play are sent to listenbrainz.test:8100.")).toBeVisible();
	await expect(key).toHaveCount(0);

	// The choice is remembered
	await page.reload();
	await expect(section.getByTestId("disconnect-scrobbling")).toBeVisible();
	await section.getByTestId("disconnect-scrobbling").click();
	await expect(key).toBeVisible();
	await expect(key).toHaveValue("");
});

test("reports songs which were listened to, not those which were barely heard", async ({ page, request }) => {
	const key = makeKey();
	const token = await login(request, LOCAL_USER);
	const connected = await request.put(`${POLARIS_URL}/api/scrobbling`, {
		headers: authorization(token),
		data: { key },
	});
	expect(connected.status()).toBe(200);

	// Test songs last for 3 seconds. The web client is told that all but the first are much
	// longer, so that playing them this long is not enough.
	await page.route(/\/api\/(album|songs)/, async (route) => {
		// Unlike the browser, the tests do not know the host names of the services
		const url = route.request().url().replace(/^http:\/\/[^/]+/, POLARIS_URL);
		const response = await route.fetch({ url });
		const json = await response.json();
		for (const song of json.songs ?? []) {
			song.duration = song.title === FIRST_SONG ? 3 : 600;
		}
		await route.fulfill({ response, json });
	});
	await signIn(page, LOCAL_USER, ALBUM_PAGE);
	await page.getByTestId("play-all").click();

	await expect
		.poll(async () => (await received(request, key)).playing.length, { timeout: 20_000 })
		.toBeGreaterThanOrEqual(3);
	const { playing, listens } = await received(request, key);
	expect(playing[0]).toBe(FIRST_SONG);
	expect(new Set(playing).size).toBe(playing.length);
	expect(listens).toEqual([FIRST_SONG]);
});

test("keeps listens while the Polaris server cannot be reached", async ({ page, request }) => {
	const key = makeKey();
	const token = await login(request, LOCAL_ADMIN);
	await request.put(`${POLARIS_URL}/api/scrobbling`, {
		headers: authorization(token),
		data: { key },
	});

	let isOffline = true;
	let attempts = 0;
	await page.route("**/api/listens", (route) => {
		attempts += 1;
		return isOffline ? route.abort() : route.continue();
	});
	await signIn(page, LOCAL_ADMIN, ALBUM_PAGE);
	await page.getByTestId("play-all").click();
	await expect.poll(() => attempts).toBeGreaterThan(0);
	expect((await received(request, key)).listens).toEqual([]);

	isOffline = false;
	await page.getByText("skip_next", { exact: true }).click();
	await expect
		.poll(async () => (await received(request, key)).listens)
		.toContain(FIRST_SONG);
});
