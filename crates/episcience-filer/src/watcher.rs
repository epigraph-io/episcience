//! The watcher: a polling scan of a root directory for run directories.
//!
//! What counts as a run directory. The root holds campaign directories and a
//! campaign directory holds cell directories: run directories sit exactly at
//! `<campaign>/<cell>` below the root (walked sorted, not following
//! symlinks). A cell directory that holds a manifest or a `RUN.json` at its
//! top level is a run directory; the walk never descends into a run (what is
//! below is the run's data).
//!
//! A manifest or `RUN.json` directly in a campaign directory (or in the root)
//! is a stray contract file. It is reported as a scan error naming its path,
//! on every scan until it is removed, and is never journaled; the directory
//! is not treated as a run, so every cell below it is still scanned.
//!
//! A run directory nested one level too deep is not filed but not hidden
//! either: in a cell directory with no contract file, each manifest or
//! `RUN.json` in a subdirectory (`<campaign>/<cell>/<dir>/RUN.json`, which is
//! also where every run lands when the root is set one level too high) is
//! reported as a scan error naming its path, like a stray file. Nothing two
//! or more levels below a cell directory is looked at.
//!
//! The completeness signal is the manifest. A manifest lists the digest of
//! every other file, `RESULT.json` included, so it can only be written
//! after them: a run directory WITH `MANIFEST.sha256` or `MANIFEST.b3` is
//! complete and is validated; one with `RUN.json` and no manifest is still
//! running and is left alone (reported as pending, never journaled).
//!
//! A complete directory can still be caught half-copied (a sync that
//! delivers the manifest first). It is then journaled as rejected, and
//! because a rejected run is re-validated on every scan and a run line is
//! keyed on its outcome, the scan that sees the finished copy journals the
//! acceptance. An accepted run (same directory, same manifest hash) is
//! skipped without re-hashing.
//!
//! A directory below the root that cannot be scanned is not an error of the
//! filer: one bad directory must neither stop the scan nor be silently
//! skipped. A directory whose name is not UTF-8, or whose listing fails, is
//! journaled as a rejection ([`Rejection::UnscannableDirectory`]) under its
//! path (a non-UTF-8 name rendered as `crate::manifest::utf8_name` does), with
//! no campaign or cell, and its subtree is skipped; every other directory is
//! still scanned. A cell directory with no contract file is listed too, so one
//! that cannot be read is reported the same way. Only a failure to list the
//! root itself, a directory that vanished between being listed and being
//! walked, a stray contract file and a run directory nested below a cell
//! are reported as `errors` and not journaled.
//!
//! Nothing is ever written under the root. The only output is the journal.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::Duration;

use serde::Serialize;

use crate::contract::{read_contract_bytes, MAX_MANIFEST_BYTES, RUN_FILE};
use crate::errors::FilerError;
use crate::journal::{Journal, Outcome, RunEntry};
use crate::manifest::{utf8_name, HashAlgorithm};
use crate::plan::build_plan;
use crate::validate::{validate_run_dir, Rejection, Validation, ValidatorOptions};

/// Watcher settings.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WatcherOptions {
    pub validator: ValidatorOptions,
}

/// The depth of a cell (run) directory below the root: `<campaign>/<cell>`.
const CELL_DEPTH: usize = 2;

/// What one scan found and did.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct ScanSummary {
    /// Complete run directories seen.
    pub complete: usize,
    /// Run lines appended with outcome accepted.
    pub journaled_accepted: usize,
    /// Run lines appended with outcome rejected.
    pub journaled_rejected: usize,
    /// Complete run directories whose current state was already journaled.
    pub already_journaled: usize,
    /// Record lines appended.
    pub records_written: usize,
    /// Run directories with `RUN.json` and no manifest yet.
    pub pending: Vec<String>,
    /// Directories below the root that could not be scanned (each is
    /// journaled as a rejection).
    pub unscannable: Vec<String>,
    /// The root could not be listed, a directory vanished or could not be
    /// resolved mid-scan, a contract file sits at campaign (or root) level,
    /// or one sits in a subdirectory of a cell that is not a run (not
    /// journaled).
    pub errors: Vec<String>,
}

/// Run directories under a root, as one walk found them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Discovery {
    /// Complete run directories: (relative name, path), sorted.
    pub complete: Vec<(String, PathBuf)>,
    /// Run directories still running (relative names), sorted.
    pub pending: Vec<String>,
    /// Directories below the root that cannot be scanned: (relative name,
    /// reason), in walk order. Their subtrees are skipped.
    pub unscannable: Vec<(String, String)>,
    pub errors: Vec<String>,
}

/// The polling watcher over one root.
#[derive(Debug, Clone)]
pub struct Watcher {
    root: PathBuf,
    options: WatcherOptions,
}

fn is_present(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok()
}

/// `name` below the directory rendered as `rel` (`.` is the root).
fn join_rel(rel: &str, name: &str) -> String {
    if rel == "." {
        name.to_string()
    } else {
        format!("{rel}/{name}")
    }
}

/// The contract files that make a directory a run directory: either
/// manifest, then `RUN.json`.
fn run_markers() -> impl Iterator<Item = &'static str> {
    HashAlgorithm::ALL
        .iter()
        .map(|a| a.manifest_file())
        .chain([RUN_FILE])
}

impl Watcher {
    #[must_use]
    pub fn new(root: impl Into<PathBuf>, options: WatcherOptions) -> Self {
        Self {
            root: root.into(),
            options,
        }
    }

    #[must_use]
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Walk the root for run directories. Reads only.
    #[must_use]
    pub fn discover(&self) -> Discovery {
        let mut found = Discovery::default();
        self.walk(&self.root, ".", 0, &mut found);
        found
    }

    fn walk(&self, dir: &Path, rel: &str, depth: usize, found: &mut Discovery) {
        if depth == CELL_DEPTH {
            Self::visit_cell(dir, rel, found);
            return;
        }
        // The root or a campaign directory: never a run directory itself.
        let level = if depth == 0 { "root" } else { "campaign" };
        for name in run_markers().filter(|name| is_present(&dir.join(name))) {
            found.errors.push(format!(
                "{}: stray {name} at {level} level; run directories sit exactly at \
                 <campaign>/<cell>, so it is not filed (the directories below are still scanned)",
                join_rel(rel, name)
            ));
        }
        // (rendered name, whether the name is UTF-8, real path)
        let mut children: Vec<(String, bool, PathBuf)> = Vec::new();
        let listing = fs::read_dir(dir).and_then(|reader| {
            for entry in reader {
                let entry = entry?;
                // A symlink is not a directory here: the walk never follows
                // one out of (or around) the root.
                if entry.file_type()?.is_dir() {
                    let (name, utf8) = match utf8_name(&entry.file_name()) {
                        Ok(name) => (name, true),
                        Err(rendered) => (rendered, false),
                    };
                    children.push((name, utf8, entry.path()));
                }
            }
            Ok(())
        });
        if let Err(e) = listing {
            if depth == 0 || e.kind() == io::ErrorKind::NotFound {
                found.errors.push(format!("{rel}: {e}"));
            } else {
                found
                    .unscannable
                    .push((rel.to_string(), format!("listing it failed: {e}")));
            }
            return;
        }
        children.sort();
        for (name, utf8, path) in children {
            let child_rel = join_rel(rel, &name);
            if utf8 {
                // Recurse on the entry's real path, never on a rebuilt name.
                self.walk(&path, &child_rel, depth + 1, found);
            } else {
                found
                    .unscannable
                    .push((child_rel, "its name is not UTF-8".to_string()));
            }
        }
    }

    /// A cell directory: complete with a manifest, pending with only a
    /// `RUN.json`, and otherwise not a run directory (yet). The walk does not
    /// descend into a run. A cell without contract files is listed, so that
    /// one that cannot be read is reported rather than skipped, and each of
    /// its subdirectories is checked for contract files, so that a run
    /// directory nested one level too deep is reported rather than hidden.
    fn visit_cell(dir: &Path, rel: &str, found: &mut Discovery) {
        let has_manifest = HashAlgorithm::ALL
            .iter()
            .any(|a| is_present(&dir.join(a.manifest_file())));
        if has_manifest {
            found.complete.push((rel.to_string(), dir.to_path_buf()));
            return;
        }
        if is_present(&dir.join(RUN_FILE)) {
            found.pending.push(rel.to_string());
            return;
        }
        // (rendered name, real path) of each subdirectory, symlinks excluded.
        let mut subdirs: Vec<(String, PathBuf)> = Vec::new();
        let listing = fs::read_dir(dir).and_then(|reader| {
            for entry in reader {
                let entry = entry?;
                if entry.file_type()?.is_dir() {
                    let name = utf8_name(&entry.file_name()).unwrap_or_else(|rendered| rendered);
                    subdirs.push((name, entry.path()));
                }
            }
            Ok(())
        });
        if let Err(e) = listing {
            if e.kind() == io::ErrorKind::NotFound {
                found.errors.push(format!("{rel}: {e}"));
            } else {
                found
                    .unscannable
                    .push((rel.to_string(), format!("listing it failed: {e}")));
            }
            return;
        }
        subdirs.sort();
        for (name, path) in subdirs {
            for marker in run_markers().filter(|marker| is_present(&path.join(marker))) {
                found.errors.push(format!(
                    "{}: {marker} one level below a cell directory; run directories sit \
                     exactly at <campaign>/<cell> (is the filer root the directory holding \
                     the campaigns?), so it is not filed",
                    join_rel(&join_rel(rel, &name), marker)
                ));
            }
        }
    }

    /// One scan: validate every complete run directory whose current state
    /// is not journaled yet and append the outcome (and, when accepted, the
    /// shadow plan) to `journal`. Sends nothing anywhere.
    pub fn scan_once(&self, journal: &mut Journal) -> Result<ScanSummary, FilerError> {
        let found = self.discover();
        let mut summary = ScanSummary {
            complete: found.complete.len(),
            pending: found.pending,
            unscannable: found
                .unscannable
                .iter()
                .map(|(rel, _)| rel.clone())
                .collect(),
            errors: found.errors,
            ..ScanSummary::default()
        };

        for (rel, dir) in found.complete {
            // Read like any contract file: a manifest that is a symlink (to
            // `/dev/zero`, say), a FIFO or oversized is never read here.
            let manifest_hash = HashAlgorithm::ALL.iter().find_map(|algorithm| {
                read_contract_bytes(&dir.join(algorithm.manifest_file()), MAX_MANIFEST_BYTES)
                    .ok()
                    .map(|bytes| algorithm.tagged(&algorithm.hash_bytes(&bytes)))
            });
            if let Some(hash) = &manifest_hash {
                if journal.is_accepted(&rel, hash) {
                    summary.already_journaled += 1;
                    continue;
                }
            }

            let validation = match validate_run_dir(&dir, &self.options.validator) {
                Ok(validation) => validation,
                Err(e) => {
                    summary.errors.push(format!("{rel}: {e}"));
                    continue;
                }
            };
            let (entry, records) = match validation {
                Validation::Accepted(valid) => {
                    let records = build_plan(&valid);
                    let entry = RunEntry::new(
                        rel,
                        Some(valid.manifest.manifest_hash.clone()),
                        Outcome::Accepted,
                        Some(valid.run.campaign.clone()),
                        Some(valid.run.cell.clone()),
                        Vec::new(),
                        valid.warnings.clone(),
                        records.iter().map(|r| r.key_id.clone()).collect(),
                    )?;
                    (entry, records)
                }
                Validation::Rejected(rejections) => {
                    let entry = RunEntry::new(
                        rel,
                        manifest_hash,
                        Outcome::Rejected,
                        None,
                        None,
                        rejections,
                        Vec::new(),
                        Vec::new(),
                    )?;
                    (entry, Vec::new())
                }
            };

            let appended = journal.append_run(&entry, &records)?;
            summary.records_written += appended.records;
            if appended.run {
                match entry.outcome {
                    Outcome::Accepted => summary.journaled_accepted += 1,
                    Outcome::Rejected => summary.journaled_rejected += 1,
                }
            } else {
                summary.already_journaled += 1;
            }
        }

        // Keyed by the path alone: there is no contract to read a campaign
        // or cell from, and nothing below the directory is trusted.
        for (rel, detail) in found.unscannable {
            let entry = RunEntry::new(
                rel,
                None,
                Outcome::Rejected,
                None,
                None,
                vec![Rejection::UnscannableDirectory { detail }],
                Vec::new(),
                Vec::new(),
            )?;
            if journal.append_run(&entry, &[])?.run {
                summary.journaled_rejected += 1;
            }
        }
        Ok(summary)
    }

    /// Scan every `interval` until `stop` is set, handing each summary to
    /// `on_scan`. The sleep is sliced so a stop is honored within a second.
    pub fn run(
        &self,
        journal: &mut Journal,
        interval: Duration,
        stop: &AtomicBool,
        mut on_scan: impl FnMut(&ScanSummary),
    ) -> Result<(), FilerError> {
        let slice = Duration::from_millis(250);
        while !stop.load(Ordering::Relaxed) {
            let summary = self.scan_once(journal)?;
            on_scan(&summary);
            let mut slept = Duration::ZERO;
            while slept < interval && !stop.load(Ordering::Relaxed) {
                let step = slice.min(interval - slept);
                thread::sleep(step);
                slept += step;
            }
        }
        Ok(())
    }
}
