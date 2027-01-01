import { test, expect, type APIRequestContext, type Page } from "@playwright/test";

import { LOCAL_USER, authorization, login, POLARIS_URL } from "./support/polaris";

const DROPPEDNEEDLE_URL = "http://127.0.0.1:8688";

interface Album {
	id: string;
	artist: string;
	title: string;
}

/** Adds an album to the catalog which no other test knows about */
async function addAlbum(request: APIRequestContext): Promise<Album> {
	const suffix = crypto.randomUUID().slice(0, 8);
	const album = { artist: `Nova ${suffix}`, title: `Undertow ${suffix}` };
	const response = await request.post(`${DROPPEDNEEDLE_URL}/control/albums`, {
		data: { ...album, year: 2014, songs: ["First Light", "Afterglow"] },
	});
	return { id: (await response.json()).id, ...album };
}

async function updateRequest(request: APIRequestContext, album: Album, fields: object) {
	await request.patch(`${DROPPEDNEEDLE_URL}/control/requests/${album.id}`, { data: fields });
}

async function search(page: Page, query: string) {
	await page.goto("/#/search");
	await page.getByLabel("username").fill(LOCAL_USER.name);
	await page.getByLabel("password").fill(LOCAL_USER.password);
	await page.getByTestId("submit-login").click();
	await page.waitForURL("**/search");
	await page.locator("#search").fill(query);
}

for (const device of ["desktop", "phone"]) {
	test.describe(device, () => {
		if (device === "phone") {
			test.use({ viewport: { width: 390, height: 760 }, isMobile: true, hasTouch: true });
		}

		test("gets a missing album and plays it", async ({ page, request }) => {
			const album = await addAlbum(request);
			await search(page, album.artist);
			const row = page.getByTestId("catalog-album").filter({ hasText: album.title });
			await row.getByRole("button", { name: `Get ${album.title}` }).click();
			await expect(row.getByText("Searching")).toBeVisible();

			await updateRequest(request, album, {
				status: "downloading",
				task_state: "downloading",
				progress: 42,
			});
			await expect(row.getByText("42%")).toBeVisible();
			await expect(row.getByRole("progressbar")).toHaveAttribute("aria-valuenow", "42");

			await request.post(`${DROPPEDNEEDLE_URL}/control/requests/${album.id}/download`);
			await row.getByRole("button", { name: `Play ${album.title}` }).click({ timeout: 30_000 });
			await expect(page.getByText("First Light").first()).toBeVisible();

			// From now on it is found like any other album
			await page.reload();
			await page.locator("#search").fill(album.title);
			await expect(page.getByText("2 songs found")).toBeVisible();
			await expect(page.getByText("No other albums found.")).toBeVisible();
		});

		test("shows an album before getting it", async ({ page, request }) => {
			const album = await addAlbum(request);
			await search(page, album.title);
			await page.getByTestId("catalog-album").getByRole("link").click();
			await expect(page.getByTestId("catalog-song")).toHaveText([/First Light/, /Afterglow/]);
			await page.getByTestId("get-album").click();
			await expect(page.getByTestId("album-request")).toHaveAttribute("data-status", "searching");

			// The results are still there when going back
			await page.goBack();
			await expect(page.getByTestId("catalog-album").getByText("Searching")).toBeVisible();
		});

		test("lists requests, which can be made again, cancelled and removed", async ({ page, request }) => {
			const album = await addAlbum(request);
			const token = await login(request, LOCAL_USER);
			await request.put(`${POLARIS_URL}/api/album_requests/${album.id}`, { headers: authorization(token) });
			await updateRequest(request, album, { status: "failed", error_message: "Nothing matched" });

			await search(page, "");
			await page.getByTestId("requests").click();
			const row = page.getByTestId("request-row").filter({ hasText: album.title });
			await expect(row.getByText("Nothing matched")).toBeVisible();

			await row.getByTestId("try-again").click();
			await expect(row.getByText("Searching")).toBeVisible();
			await row.getByRole("button", { name: `Cancel ${album.title}` }).click();
			await expect(row).toHaveCount(0);
			await expect
				.poll(async () => (await request.get(`${DROPPEDNEEDLE_URL}/control/requests/${album.id}`)).json())
				.toMatchObject({ status: "cancelled" });
		});
	});
}

test("does not look up queries which use the search syntax", async ({ page, request }) => {
	const album = await addAlbum(request);
	await search(page, `artist = "${album.artist}"`);
	await expect(page.getByText("No songs")).toBeVisible();
	await expect(page.getByTestId("catalog")).toHaveCount(0);
});
