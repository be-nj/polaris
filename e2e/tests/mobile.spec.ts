import { test, expect, Page } from "@playwright/test";

import { LOCAL_USER } from "./support/polaris";

test.use({ viewport: { width: 390, height: 760 }, isMobile: true, hasTouch: true });

const ALBUM_PAGE = "/#/albums/Tobokegao/Picnic";

async function signIn(page: Page, url: string) {
	await page.goto(url);
	await page.getByLabel("username").fill(LOCAL_USER.name);
	await page.getByLabel("password").fill(LOCAL_USER.password);
	await page.getByTestId("submit-login").click();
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

test("signs out from the menu", async ({ page }) => {
	await signIn(page, "/");
	await page.getByTestId("mobile-more").tap();
	await page.getByTestId("mobile-logout").tap();
	await expect(page.getByLabel("username")).toBeVisible();
});
