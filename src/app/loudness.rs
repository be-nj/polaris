//! Measures how loud songs are, so that clients can play them all at a similar volume.
//!
//! Measurements follow EBU R 128 and are performed by an external `ffmpeg` process. They are
//! kept in the cache directory. The whole collection is measured in the background after each
//! scan, one song at a time. Songs which are asked for before their turn are measured right away.

use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Instant;

use log::{error, info, warn};
use serde::{Deserialize, Serialize};
use tokio::sync::Semaphore;

use crate::app::{config, index, scanner, transcode, Error};

/// Digital silence has a peak of negative infinity, which JSON cannot represent
const MIN_PEAK_DBFS: f32 = -120.0;

#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize)]
pub struct Loudness {
	/// Loudness of the whole song. Silent songs have the lowest possible value, -70.
	pub integrated_lufs: f32,
	/// Highest level reached by the song, including in between samples
	pub true_peak_dbfs: f32,
}

#[derive(Clone)]
pub struct Manager {
	cache_dir_path: PathBuf,
	ffmpeg_path: PathBuf,
	transcode_manager: transcode::Manager,
	concurrency: Arc<Semaphore>,
}

impl Manager {
	pub fn new(
		cache_dir_path: PathBuf,
		ffmpeg_path: PathBuf,
		transcode_manager: transcode::Manager,
	) -> Self {
		Self {
			cache_dir_path,
			ffmpeg_path,
			transcode_manager,
			concurrency: Arc::new(Semaphore::new((num_cpus::get() / 2).clamp(1, 4))),
		}
	}

	pub async fn get_loudness(&self, audio_path: &Path) -> Result<Loudness, Error> {
		let metadata = tokio::fs::metadata(audio_path)
			.await
			.map_err(|e| Error::Io(audio_path.to_owned(), e))?;
		let cache_path = self.get_cache_path(audio_path, &metadata);
		if let Some(loudness) = read_from_cache(&cache_path).await {
			return Ok(loudness);
		}

		if !self.transcode_manager.is_available().await {
			return Err(Error::TranscodingUnavailable);
		}

		let _permit = self.concurrency.acquire().await;
		// May have been measured on behalf of someone else in the meantime
		if let Some(loudness) = read_from_cache(&cache_path).await {
			return Ok(loudness);
		}

		let loudness = self.measure(audio_path).await.map_err(|e| {
			warn!(
				"Could not measure the loudness of `{}`: {e}",
				audio_path.display()
			);
			Error::LoudnessMeasurement(audio_path.to_owned())
		})?;

		let serialized = bitcode::serialize(&loudness).map_err(Error::LoudnessSerialization)?;
		tokio::fs::create_dir_all(&self.cache_dir_path)
			.await
			.map_err(|e| Error::Io(self.cache_dir_path.clone(), e))?;
		tokio::fs::write(&cache_path, &serialized)
			.await
			.map_err(|e| Error::Io(cache_path.clone(), e))?;

		Ok(loudness)
	}

	/// Measures the songs of the collection whenever it has been scanned.
	pub fn measure_collection_after_scans(
		&self,
		scanner: scanner::Scanner,
		index_manager: index::Manager,
		config_manager: config::Manager,
	) {
		let manager = self.clone();
		tokio::spawn(async move {
			loop {
				scanner.wait_for_scan_completion().await;
				if manager.transcode_manager.is_available().await {
					manager
						.measure_collection(&index_manager, &config_manager)
						.await;
				}
			}
		});
	}

	async fn measure_collection(
		&self,
		index_manager: &index::Manager,
		config_manager: &config::Manager,
	) {
		let start = Instant::now();
		let mut num_songs = 0;
		let mut num_failures = 0;
		for mount in config_manager.get_mounts().await {
			// Mounts without any song are not in the index
			let Ok(songs) = index_manager.flatten(PathBuf::from(&mount.name)).await else {
				continue;
			};
			for virtual_path in songs {
				let result = match config_manager.resolve_virtual_path(&virtual_path).await {
					Ok(audio_path) => self.get_loudness(&audio_path).await,
					Err(e) => Err(e),
				};
				num_songs += 1;
				match result {
					Ok(_) => (),
					Err(Error::LoudnessMeasurement(_)) => num_failures += 1,
					Err(e) => {
						num_failures += 1;
						error!("Error while measuring loudness: {e}");
					}
				}
			}
		}
		info!(
			"Checked the loudness of {num_songs} songs in {} seconds ({num_failures} could not be measured)",
			start.elapsed().as_millis() as f32 / 1000.0
		);
	}

	fn get_cache_path(&self, audio_path: &Path, metadata: &std::fs::Metadata) -> PathBuf {
		let mut hasher = DefaultHasher::new();
		audio_path.hash(&mut hasher);
		metadata.len().hash(&mut hasher);
		metadata.modified().ok().hash(&mut hasher);
		self.cache_dir_path
			.join(format!("{:016x}.loudness", hasher.finish()))
	}

	async fn measure(&self, audio_path: &Path) -> Result<Loudness, String> {
		let output = tokio::process::Command::new(&self.ffmpeg_path)
			.args([
				"-nostdin",
				"-hide_banner",
				"-nostats",
				"-threads",
				"1",
				"-i",
			])
			.arg(audio_path)
			.args(["-map", "0:a:0", "-vn", "-sn", "-dn"])
			.args(["-af", "ebur128=peak=true", "-f", "null", "-"])
			.stdin(Stdio::null())
			.stdout(Stdio::null())
			.stderr(Stdio::piped())
			.kill_on_drop(true)
			.output()
			.await
			.map_err(|e| e.to_string())?;

		let log = String::from_utf8_lossy(&output.stderr);
		if !output.status.success() {
			let reason = log.trim().lines().last().unwrap_or_default();
			return Err(format!("ffmpeg failed ({}): {reason}", output.status));
		}
		parse_summary(&log).ok_or_else(|| "ffmpeg did not report any loudness".to_owned())
	}
}

async fn read_from_cache(cache_path: &Path) -> Option<Loudness> {
	let serialized = tokio::fs::read(cache_path).await.ok()?;
	bitcode::deserialize(&serialized).ok()
}

/// Reads the summary which the `ebur128` filter writes at the end of the log of ffmpeg.
fn parse_summary(log: &str) -> Option<Loudness> {
	let (_, summary) = log.rsplit_once("Summary:")?;
	let read_value = |label: &str| {
		summary
			.lines()
			.find_map(|line| line.trim().strip_prefix(label))?
			.split_whitespace()
			.next()?
			.parse::<f32>()
			.ok()
			.filter(|v| !v.is_nan())
	};
	Some(Loudness {
		integrated_lufs: read_value("I:")?,
		true_peak_dbfs: read_value("Peak:")?.max(MIN_PEAK_DBFS),
	})
}

#[cfg(test)]
mod test {
	use super::*;
	use crate::app::test::{Context, ContextBuilder};
	use crate::test_name;

	const FLAC: &str = "test-data/formats/sample.flac";

	fn make_manager(test_directory: &Path, ctx: &Context, ffmpeg_path: &str) -> Manager {
		let transcode_manager = transcode::Manager::new(
			test_directory.join("transcodes"),
			ffmpeg_path.into(),
			ctx.config_manager.clone(),
		);
		Manager::new(
			test_directory.join("loudness"),
			ffmpeg_path.into(),
			transcode_manager,
		)
	}

	fn count_measurements(manager: &Manager) -> usize {
		std::fs::read_dir(&manager.cache_dir_path).map_or(0, |entries| entries.count())
	}

	#[test]
	fn can_parse_summary() {
		let log = "
[Parsed_ebur128_0 @ 0x5581] t: 0.4  TARGET:-23 LUFS  M: -20.1 S:-120.7  I: -20.1 LUFS  LRA: 0.0 LU
[Parsed_ebur128_0 @ 0x5581] Summary:

  Integrated loudness:
    I:          -7.4 LUFS
    Threshold: -17.6 LUFS

  Loudness range:
    LRA:         3.9 LU
    Threshold: -27.5 LUFS

  True peak:
    Peak:        0.5 dBFS
";
		assert_eq!(
			parse_summary(log),
			Some(Loudness {
				integrated_lufs: -7.4,
				true_peak_dbfs: 0.5
			})
		);
	}

	#[test]
	fn silence_has_finite_values() {
		let log = "Summary:\n  I: -70.0 LUFS\n  Peak: -inf dBFS\n";
		assert_eq!(
			parse_summary(log),
			Some(Loudness {
				integrated_lufs: -70.0,
				true_peak_dbfs: MIN_PEAK_DBFS
			})
		);
	}

	#[test]
	fn incomplete_logs_are_rejected() {
		assert_eq!(parse_summary(""), None);
		assert_eq!(parse_summary("Summary:\n  I: -12.0 LUFS\n"), None);
		assert_eq!(
			parse_summary("Summary:\n  I: nan LUFS\n  Peak: 0.0 dBFS\n"),
			None
		);
	}

	#[tokio::test]
	async fn measurements_are_cached() {
		let builder = ContextBuilder::new(test_name!());
		let directory = builder.test_directory.clone();
		let ctx = builder.build().await;
		let manager = make_manager(&directory, &ctx, "ffmpeg");
		if !manager.transcode_manager.is_available().await {
			eprintln!("Skipping test because ffmpeg is not installed");
			return;
		}

		let measured = manager.get_loudness(Path::new(FLAC)).await.unwrap();
		assert!(measured.integrated_lufs >= -70.0 && measured.integrated_lufs < 0.0);
		assert_eq!(count_measurements(&manager), 1);

		// Does not need ffmpeg the second time
		let offline_manager = make_manager(&directory, &ctx, "not-a-real-ffmpeg");
		let cached = offline_manager.get_loudness(Path::new(FLAC)).await.unwrap();
		assert_eq!(cached, measured);
	}

	#[tokio::test]
	async fn reports_missing_ffmpeg() {
		let builder = ContextBuilder::new(test_name!());
		let directory = builder.test_directory.clone();
		let ctx = builder.build().await;
		let manager = make_manager(&directory, &ctx, "not-a-real-ffmpeg");
		assert!(matches!(
			manager.get_loudness(Path::new(FLAC)).await,
			Err(Error::TranscodingUnavailable)
		));
	}

	#[tokio::test]
	async fn reports_files_without_audio() {
		let builder = ContextBuilder::new(test_name!());
		let directory = builder.test_directory.clone();
		let ctx = builder.build().await;
		let manager = make_manager(&directory, &ctx, "ffmpeg");
		if !manager.transcode_manager.is_available().await {
			eprintln!("Skipping test because ffmpeg is not installed");
			return;
		}
		assert!(matches!(
			manager.get_loudness(Path::new("Cargo.toml")).await,
			Err(Error::LoudnessMeasurement(_))
		));
		assert_eq!(count_measurements(&manager), 0);
	}

	#[tokio::test]
	async fn collection_is_measured_after_scan() {
		let builder = ContextBuilder::new(test_name!()).mount("root", "test-data/small-collection");
		let directory = builder.test_directory.clone();
		let ctx = builder.build().await;
		let manager = make_manager(&directory, &ctx, "ffmpeg");
		if !manager.transcode_manager.is_available().await {
			eprintln!("Skipping test because ffmpeg is not installed");
			return;
		}

		manager.measure_collection_after_scans(
			ctx.scanner.clone(),
			ctx.index_manager.clone(),
			ctx.config_manager.clone(),
		);
		ctx.scanner.run_scan().await.unwrap();

		let num_songs = ctx
			.index_manager
			.flatten(PathBuf::from("root"))
			.await
			.unwrap()
			.len();
		assert!(num_songs > 0);
		tokio::time::timeout(std::time::Duration::from_secs(60), async {
			while count_measurements(&manager) < num_songs {
				tokio::time::sleep(std::time::Duration::from_millis(50)).await;
			}
		})
		.await
		.unwrap();
	}
}
