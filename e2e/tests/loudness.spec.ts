import { test, expect, type Page } from "@playwright/test";

import { LOCAL_USER, POLARIS_URL, SONG_PATH, authorization, login } from "./support/polaris";

const LOUDNESS = `${POLARIS_URL}/api/loudness/${encodeURIComponent(SONG_PATH)}`;

function readVolume(page: Page) {
	return page.locator("audio").evaluate((audio: HTMLAudioElement) => audio.volume);
}

test("measures the loudness of songs", async ({ request }) => {
	const token = await login(request, LOCAL_USER);
	const response = await request.get(LOUDNESS, { headers: authorization(token) });
	expect(response.status()).toBe(200);
	const loudness = await response.json();
	expect(loudness.integrated_lufs).toBeGreaterThan(-70);
	expect(loudness.integrated_lufs).toBeLessThan(0);
	expect(loudness.true_peak_dbfs).toBeGreaterThan(loudness.integrated_lufs);
});

test("plays songs at a similar volume unless told otherwise", async ({ page }) => {
	const loudness = { integrated_lufs: -8, true_peak_dbfs: 0.5 };
	const quiet = { integrated_lufs: -26, true_peak_dbfs: -1 };
	await page.route("**/api/loudness/**", (route) => {
		const isFirstSong = decodeURIComponent(route.request().url()).includes("/01 - ");
		return route.fulfill({ json: isFirstSong ? loudness : quiet });
	});

	await page.goto("/#/albums/Khemmis/Hunted");
	await page.getByLabel("username").fill(LOCAL_USER.name);
	await page.getByLabel("password").fill(LOCAL_USER.password);
	await page.getByTestId("submit-login").click();
	await page.getByTestId("play-all").click();

	// Loud songs are turned down by 12 dB, quiet ones play at full volume
	await expect.poll(() => readVolume(page)).toBeCloseTo(Math.pow(10, -12 / 20), 3);
	await page.getByText("skip_next", { exact: true }).click();
	await expect.poll(() => readVolume(page)).toBe(1);
	await page.getByText("skip_previous", { exact: true }).click();
	await expect.poll(() => readVolume(page)).toBeCloseTo(Math.pow(10, -12 / 20), 3);

	await page.goto("/#/settings/preferences");
	const toggle = page.getByRole("switch", { name: "Play all songs at a similar volume" });
	await expect(toggle).toBeChecked();
	await toggle.click();
	await expect.poll(() => readVolume(page)).toBe(1);

	// The choice is remembered
	await page.reload();
	await expect(toggle).not.toBeChecked();
});
