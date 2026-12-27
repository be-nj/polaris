import { test, expect, Locator, Page } from "@playwright/test";

import { LOCAL_USER } from "./support/polaris";

test.use({ viewport: { width: 390, height: 760 }, isMobile: true, hasTouch: true });

const ALBUM_PAGE = "/#/albums/Tobokegao/Picnic";

async function signIn(page: Page, url: string) {
	await page.goto(url);
	await page.getByLabel("username").fill(LOCAL_USER.name);
	await page.getByLabel("password").fill(LOCAL_USER.password);
	await page.getByTestId("submit-login").click();
}

// Playwright can only tap: slide a finger with the protocol of the browser
async function slideFinger(page: Page, from: { x: number, y: number }, to: { x: number, y: number }) {
	const session = await page.context().newCDPSession(page);
	const steps = 10;
	await session.send("Input.dispatchTouchEvent", { type: "touchStart", touchPoints: [from] });
	for (let step = 1; step <= steps; step++) {
		const point = {
			x: from.x + (to.x - from.x) * step / steps,
			y: from.y + (to.y - from.y) * step / steps,
		};
		await session.send("Input.dispatchTouchEvent", { type: "touchMove", touchPoints: [point] });
		await page.waitForTimeout(20);
	}
	await session.send("Input.dispatchTouchEvent", { type: "touchEnd", touchPoints: [] });
	await session.detach();
}

async function centerOf(locator: Locator) {
	const box = await locator.boundingBox();
	if (!box) {
		throw new Error("Element is not visible");
	}
	return { x: box.x + box.width / 2, y: box.y + box.height / 2 };
}

async function queueAlbum(page: Page) {
	await signIn(page, ALBUM_PAGE);
	await page.getByTestId("queue-all").tap();
	await page.getByTestId("mobile-queue").tap();
	await expect(page.getByTestId("playlist-song").nth(2)).toBeVisible();
}

test("opens every section from the navigation bar and its menu", async ({ page }) => {
	await signIn(page, "/");
	await page.waitForURL("**/albums");
	await expect(page.getByTestId("album").first()).toBeVisible();

	for (const section of ["artists", "search", "queue"]) {
		await page.getByTestId(`mobile-${section}`).tap();
		await page.waitForURL(`**/${section}`);
	}

	for (const section of ["playlists", "genres", "files", "settings"]) {
		await page.getByTestId("mobile-more").tap();
		await page.getByTestId(`mobile-${section}`).tap();
		await page.waitForURL(`**/${section}**`);
		await expect(page.getByTestId("mobile-menu")).toHaveCount(0);
	}
});

test("plays an album from the song that was tapped", async ({ page }) => {
	await signIn(page, ALBUM_PAGE);
	await expect(page.getByTestId("mini-player")).toBeHidden();

	const songs = page.getByRole("button", { name: "More actions" });
	await expect(songs.first()).toBeVisible();
	const songCount = await songs.count();
	expect(songCount).toBeGreaterThan(2);

	await songs.nth(1).locator("..").tap({ position: { x: 60, y: 10 } });
	await expect(page.getByTestId("mini-player")).toBeVisible();

	// The player opens over the page, and the back button closes it
	await page.getByTestId("expand-player").tap();
	await page.waitForURL("**/now-playing");
	await expect(page.getByTestId("mini-player")).toHaveCount(0);
	await page.goBack();
	await expect(page.getByTestId("mini-player")).toBeVisible();

	await page.getByTestId("mobile-queue").tap();
	await expect(page.getByTestId("playlist-song")).toHaveCount(songCount);
});

test("queues and removes a song from the menu of its row", async ({ page }) => {
	await signIn(page, ALBUM_PAGE);
	await page.getByRole("button", { name: "More actions" }).first().tap();
	await page.locator("#floating-widget").getByText("Queue", { exact: true }).tap();

	await page.getByTestId("mobile-queue").tap();
	await expect(page.getByTestId("playlist-song")).toHaveCount(1);
	await page.getByRole("button", { name: "More actions" }).tap();
	await page.locator("#floating-widget").getByText("Remove", { exact: true }).tap();
	await expect(page.getByTestId("playlist-song")).toHaveCount(0);
});

test("reorders the queue by dragging the handle of a song", async ({ page }) => {
	await queueAlbum(page);
	const songs = page.getByTestId("playlist-song");
	const handles = page.getByTestId("reorder-handle");
	// Leaves out the icon which marks the current song
	const title = async (index: number) => (await songs.nth(index).innerText()).replace("play_arrow", "").trim();
	const [first, second, third] = [await title(0), await title(1), await title(2)];
	expect(new Set([first, second, third]).size).toBe(3);

	const target = await centerOf(handles.nth(2));
	await slideFinger(page, await centerOf(handles.nth(0)), { x: target.x, y: target.y + 10 });

	await expect.poll(async () => [await title(0), await title(1), await title(2)]).toEqual([second, third, first]);
});

test("seeks by sliding along the playback position", async ({ page }) => {
	await queueAlbum(page);
	await page.getByTestId("expand-player").tap();
	const waveform = page.getByTestId("player").locator("canvas").first();
	await expect(waveform).toBeVisible();
	const audio = page.locator("audio");
	await expect.poll(() => audio.evaluate((e: HTMLAudioElement) => e.duration)).toBeGreaterThan(0);
	await audio.evaluate((e: HTMLAudioElement) => e.pause());

	const box = (await waveform.boundingBox())!;
	const y = box.y + box.height / 2;
	await slideFinger(page, { x: box.x + 10, y }, { x: box.x + box.width / 2, y });

	const progress = () => audio.evaluate((e: HTMLAudioElement) => e.currentTime / e.duration);
	await expect.poll(async () => Math.abs(await progress() - 0.5)).toBeLessThan(0.05);
});

test("asks before deleting a playlist", async ({ page }) => {
	const name = "Phone Playlist";
	await queueAlbum(page);
	await page.getByTestId("save-playlist").tap();
	await page.getByLabel("Playlist Name").fill(name);
	await page.getByTestId("submit-save-playlist").tap();
	await page.getByTestId("mobile-more").tap();
	await page.getByTestId("mobile-playlists").tap();

	// The whole row opens the playlist, not only its name
	const row = page.getByTestId("saved-playlist").filter({ hasText: name });
	const box = (await row.boundingBox())!;
	await row.tap({ position: { x: box.width - 10, y: box.height / 2 } });
	await page.waitForURL("**/playlists/**");

	page.once("dialog", dialog => dialog.dismiss());
	await page.getByTestId("delete-playlist").tap();
	await expect(page).toHaveURL(/playlists\/Phone/);

	page.once("dialog", dialog => dialog.accept());
	await page.getByTestId("delete-playlist").tap();
	await page.waitForURL(/playlists$/);
	await expect(row).toHaveCount(0);
});

test("moves the navigation bar aside when the phone is held sideways", async ({ page }) => {
	await page.setViewportSize({ width: 760, height: 360 });
	await queueAlbum(page);

	const navigation = (await page.getByTestId("mobile-navigation").boundingBox())!;
	expect(navigation.x).toBe(0);
	expect(navigation.height).toBe(360);
	expect(navigation.width).toBeLessThan(120);
	expect((await page.getByTestId("mini-player").boundingBox())!.x).toBeGreaterThanOrEqual(navigation.width);

	// Menus open next to the button which was tapped, inside the window
	await page.getByRole("button", { name: "More actions" }).first().tap();
	await expect(page.locator("#floating-widget").getByText("Remove", { exact: true })).toBeInViewport({ ratio: 1 });
});

test("signs out from the menu", async ({ page }) => {
	await signIn(page, "/");
	await page.getByTestId("mobile-more").tap();
	await page.getByTestId("mobile-logout").tap();
	await expect(page.getByLabel("username")).toBeVisible();
});
