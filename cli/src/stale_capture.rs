//! Refuses captures from a Studio that holds older place data than the project.
//!
//! `carbon serve` builds the place from `*.carbon.data` once and ignores later
//! changes to it. When Git replaces that data underneath a running serve (a
//! merge or checkout that brings another branch's place change), Studio still
//! holds the place it loaded, and capturing it would write that old place back
//! over the newer one.
//!
//! The serve records a digest of the data directory for its session when it
//! builds the place and after each capture it commits, in
//! `~/.carbon/loaded-place-data/<session token>.json`. A capture (the serve's
//! own, or `carbon capture` of a place that session saved) goes ahead only
//! while the data on disk still matches a digest that session recorded. The
//! record outlives the serve, so captures of a dead session's auto-recovery are
//! checked too. `CARBON_ALLOW_STALE_CAPTURE=1` skips the check for a deliberate
//! capture of an older place.

use anyhow::{bail, Context, Result};
use serde::{Deserialize, Serialize};
use std::{
	fs,
	path::{Path, PathBuf},
	process::Command,
	time::{Duration, SystemTime},
};

use crate::{project, util};

pub(crate) const STALE_MESSAGE: &str = "Studio holds a place older than the worktree's place data";
const ALLOW_ENV: &str = "CARBON_ALLOW_STALE_CAPTURE";
const RECORD_DIR: &str = "loaded-place-data";
const BACKUP_DIR: &str = "stale-captures";
const MAX_DIGESTS: usize = 64;
const RECORD_MAX_AGE: Duration = Duration::from_secs(14 * 24 * 60 * 60);

#[derive(Default, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct Record {
	project: PathBuf,
	/// Digests of the data directory this session loaded or captured, oldest first.
	digests: Vec<String>,
}

/// The serve built its place from the data on disk now.
pub(crate) fn record_loaded(project_path: &Path, session_token: &str) -> Result<()> {
	record(&record_dir()?, project_path, session_token, true)
}

/// A capture from this session committed the data on disk now. Sessions with no
/// record (serves started by an older Carbon) stay unrecorded.
pub(crate) fn record_captured(project_path: &Path, session_token: &str) -> Result<()> {
	record(&record_dir()?, project_path, session_token, false)
}

/// Fails with [`STALE_MESSAGE`] when the session recorded what it loaded and the
/// data on disk is none of the states it loaded or captured.
pub(crate) fn ensure_current(project_path: &Path, session_token: &str) -> Result<()> {
	if std::env::var_os(ALLOW_ENV).is_some_and(|value| value == "1") {
		return Ok(());
	}
	ensure_current_in(&record_dir()?, project_path, session_token)
}

pub(crate) fn is_stale(error: &anyhow::Error) -> bool {
	format!("{error:#}").contains(STALE_MESSAGE)
}

/// Copy the place a refused capture would have written to
/// `~/.carbon/stale-captures/<worktree>-<session>.rbxl`, replacing that session's
/// earlier copy, so a stale session keeps only its newest save.
pub(crate) fn back_up(project_path: &Path, session_token: &str, place: &Path) -> Result<PathBuf> {
	let directory = util::get_carbon_dir()?.join(BACKUP_DIR);
	fs::create_dir_all(&directory)?;
	let worktree = project_path
		.parent()
		.and_then(Path::parent)
		.and_then(Path::file_name)
		.and_then(|name| name.to_str())
		.unwrap_or("project");
	let session: String = session_token.chars().take(12).collect();
	let backup = directory.join(format!("{worktree}-{session}.rbxl"));
	fs::copy(place, &backup)
		.with_context(|| format!("failed to back up {} to {}", place.display(), backup.display()))?;
	Ok(backup)
}

fn record_dir() -> Result<PathBuf> {
	Ok(util::get_carbon_dir()?.join(RECORD_DIR))
}

fn record_path(directory: &Path, session_token: &str) -> Result<PathBuf> {
	if session_token.is_empty() || !session_token.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
		bail!("invalid Carbon session token for the loaded place record");
	}
	Ok(directory.join(format!("{session_token}.json")))
}

fn read_record(path: &Path) -> Result<Option<Record>> {
	match fs::read(path) {
		Ok(bytes) => {
			Ok(Some(serde_json::from_slice(&bytes).with_context(|| {
				format!("loaded place record {} is malformed", path.display())
			})?))
		}
		Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
		Err(error) => Err(error).with_context(|| format!("failed to read {}", path.display())),
	}
}

fn record(directory: &Path, project_path: &Path, session_token: &str, create: bool) -> Result<()> {
	let path = record_path(directory, session_token)?;
	let project = canonical(project_path);
	let mut record = match read_record(&path)? {
		Some(record) if record.project == project => record,
		Some(_) | None if create => Record {
			project,
			digests: Vec::new(),
		},
		Some(_) | None => return Ok(()),
	};
	let digest = data_digest(project_path)?;
	record.digests.retain(|known| *known != digest);
	record.digests.push(digest);
	if record.digests.len() > MAX_DIGESTS {
		record.digests.drain(..record.digests.len() - MAX_DIGESTS);
	}
	fs::create_dir_all(directory)?;
	let temporary = path.with_extension(format!("json.{}.tmp", std::process::id()));
	fs::write(&temporary, serde_json::to_vec_pretty(&record)?)?;
	fs::rename(&temporary, &path)?;
	if create {
		prune(directory);
	}
	Ok(())
}

fn ensure_current_in(directory: &Path, project_path: &Path, session_token: &str) -> Result<()> {
	let Some(record) = read_record(&record_path(directory, session_token)?)? else {
		return Ok(());
	};
	if record.project != canonical(project_path) {
		return Ok(());
	}
	let digest = data_digest(project_path)?;
	if record.digests.contains(&digest) {
		return Ok(());
	}
	bail!(
		"{STALE_MESSAGE} (changed by {}); restart Studio (`spark-carbon-worktree restart` or stop/start) before capturing, then redo your Studio edits",
		describe_change(&project::data_dir(project_path)?)
	)
}

/// Drop records nobody wrote for RECORD_MAX_AGE.
fn prune(directory: &Path) {
	let Ok(entries) = fs::read_dir(directory) else { return };
	let cutoff = SystemTime::now() - RECORD_MAX_AGE;
	for entry in entries.flatten() {
		if entry
			.metadata()
			.and_then(|meta| meta.modified())
			.is_ok_and(|modified| modified < cutoff)
		{
			let _ = fs::remove_file(entry.path());
		}
	}
}

fn canonical(path: &Path) -> PathBuf {
	fs::canonicalize(path).unwrap_or_else(|_| path.to_owned())
}

/// BLAKE3 over every file in the project's data directory: relative path,
/// length and bytes, in path order.
fn data_digest(project_path: &Path) -> Result<String> {
	fn walk(root: &Path, directory: &Path, files: &mut Vec<PathBuf>) -> Result<()> {
		for entry in fs::read_dir(directory).with_context(|| format!("failed to list {}", directory.display()))? {
			let path = entry?.path();
			if path.is_dir() {
				walk(root, &path, files)?;
			} else {
				files.push(path.strip_prefix(root)?.to_owned());
			}
		}
		Ok(())
	}
	let root = project::data_dir(project_path)?;
	let mut files = Vec::new();
	walk(&root, &root, &mut files)?;
	files.sort();
	let mut hasher = blake3::Hasher::new();
	for relative in files {
		let bytes = fs::read(root.join(&relative))?;
		hasher.update(relative.to_string_lossy().as_bytes());
		hasher.update(&[0]);
		hasher.update(&(bytes.len() as u64).to_le_bytes());
		hasher.update(&bytes);
	}
	Ok(hasher.finalize().to_hex().to_string())
}

/// Names what changed the data directory, from Git: uncommitted changes, or the
/// newest commit that touched it.
fn describe_change(data_dir: &Path) -> String {
	let git = |args: &[&str]| -> Option<String> {
		let directory = data_dir.parent()?;
		let name = data_dir.file_name()?;
		let output = Command::new("git")
			.arg("-C")
			.arg(directory)
			.args(args)
			.arg("--")
			.arg(name)
			.output()
			.ok()?;
		output
			.status
			.success()
			.then(|| String::from_utf8_lossy(&output.stdout).trim().to_owned())
	};
	let name = data_dir
		.file_name()
		.map(|name| name.to_string_lossy().into_owned())
		.unwrap_or_default();
	let commit = git(&["log", "-1", "--format=%h %s"]).filter(|line| !line.is_empty());
	match (git(&["status", "--porcelain"]).filter(|line| !line.is_empty()), commit) {
		(Some(_), Some(commit)) => format!("uncommitted changes to {name}; its last commit is {commit}"),
		(Some(_), None) => format!("uncommitted changes to {name}"),
		(None, Some(commit)) => format!("commit {commit}"),
		(None, None) => "a change this Studio session did not make".to_owned(),
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	fn project(root: &Path, contents: &[u8]) -> PathBuf {
		let places = root.join("places");
		fs::create_dir_all(places.join("main.carbon.data")).unwrap();
		fs::write(places.join("main.carbon.data/state.carbon"), contents).unwrap();
		let project = places.join("main.carbon.json");
		fs::write(&project, "{}").unwrap();
		project
	}

	#[test]
	fn capture_is_refused_once_the_data_changes_underneath_the_session() {
		let temp = tempfile::tempdir().unwrap();
		let records = temp.path().join("records");
		let project_path = project(temp.path(), b"loaded");
		record(&records, &project_path, "session1", true).unwrap();
		ensure_current_in(&records, &project_path, "session1").unwrap();

		fs::write(project_path.with_file_name("main.carbon.data/state.carbon"), b"merged").unwrap();
		let error = ensure_current_in(&records, &project_path, "session1").unwrap_err();
		assert!(is_stale(&error), "{error:#}");
		assert!(format!("{error:#}").contains("spark-carbon-worktree restart"));
	}

	#[test]
	fn captured_and_reverted_states_stay_current() {
		let temp = tempfile::tempdir().unwrap();
		let records = temp.path().join("records");
		let project_path = project(temp.path(), b"loaded");
		let state = project_path.with_file_name("main.carbon.data/state.carbon");
		record(&records, &project_path, "session1", true).unwrap();
		fs::write(&state, b"captured").unwrap();
		record(&records, &project_path, "session1", false).unwrap();
		ensure_current_in(&records, &project_path, "session1").unwrap();
		// `git checkout -- state.carbon` back to what the session loaded.
		fs::write(&state, b"loaded").unwrap();
		ensure_current_in(&records, &project_path, "session1").unwrap();
	}

	#[test]
	fn sessions_without_a_record_are_not_checked_or_recorded() {
		let temp = tempfile::tempdir().unwrap();
		let records = temp.path().join("records");
		let project_path = project(temp.path(), b"loaded");
		record(&records, &project_path, "old", false).unwrap();
		assert!(!records.join("old.json").exists());
		ensure_current_in(&records, &project_path, "old").unwrap();
		assert!(record(&records, &project_path, "../escape", true).is_err());
	}
}
