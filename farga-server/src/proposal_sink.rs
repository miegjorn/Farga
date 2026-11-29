//! Local sink for optimizer proposals (dry-run only).
//!
//! `OPTIMIZER_PR_MODE=dry-run` writes each rendered proposal as a file in a fixed directory
//! (default `<dirname of FARGA_DB>/optimizer/proposals`), so a human can read what the optimizer
//! would have proposed without GitHub and without losing it to a pod roll.
//!
//! The text is model-derived, so the sink is deliberately narrow:
//! - the **file name** is built only from the validated category (one of the fixed set) and the
//!   12-hex-digit hash of category + node ids; nothing the model wrote reaches a path;
//! - files are created with `create_new` (O_CREAT|O_EXCL): never overwritten, and an existing
//!   name, including a symlink planted at it, is left alone;
//! - the content is [`render_proposal`], i.e. the already sanitised text;
//! - the directory is bounded: files older than the retention period are removed and the
//!   oldest beyond the file cap are pruned. Only files whose names match our own pattern are
//!   ever deleted, and symlinks and sub-directories are never followed or touched.

use std::fs;
use std::io::{ErrorKind, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use crate::optimizer_pr::{render_proposal, Proposal, ALLOWED_CATEGORIES};

/// Most proposal files kept in the directory.
pub const MAX_FILES: usize = 100;
/// Files older than this (by modification time) are removed.
pub const RETENTION: Duration = Duration::from_secs(30 * 24 * 3600);

#[derive(Debug, Default, PartialEq, Eq)]
pub struct SinkReport {
    /// New files written.
    pub written: usize,
    /// Already there from an earlier sweep (not rewritten).
    pub existing: usize,
    pub failed: usize,
    /// Files removed by retention or the file cap.
    pub pruned: usize,
}

/// Default directory: beside the database, outside the git `docs/` tree.
pub fn default_dir(db_path: Option<&str>) -> PathBuf {
    let db = db_path.map(str::trim).filter(|s| !s.is_empty()).unwrap_or("farga.db");
    Path::new(db).parent().unwrap_or(Path::new("")).join("optimizer").join("proposals")
}

fn is_hash(s: &str) -> bool {
    s.len() == 12 && s.bytes().all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

/// `<category-with-dashes>-<12 hex>.md`, or `None` if the proposal is not exactly what
/// `build_proposals` makes (category in the fixed set, lowercase-hex hash).
pub fn file_name(p: &Proposal) -> Option<String> {
    if !ALLOWED_CATEGORIES.contains(&p.category.as_str()) || !is_hash(&p.short_hash) {
        return None;
    }
    Some(format!("{}-{}.md", p.category.replace('_', "-"), p.short_hash))
}

/// True only for names this sink could have produced (what pruning may delete).
pub fn is_our_file_name(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".md") else { return false };
    let Some((slug, hash)) = stem.rsplit_once('-') else { return false };
    is_hash(hash) && ALLOWED_CATEGORIES.iter().any(|c| c.replace('_', "-") == slug)
}

fn prepare_dir(dir: &Path) -> std::io::Result<()> {
    fs::create_dir_all(dir)?;
    let md = fs::symlink_metadata(dir)?;
    if md.file_type().is_symlink() || !md.is_dir() {
        return Err(std::io::Error::new(ErrorKind::InvalidInput, "proposals directory is not a plain directory"));
    }
    Ok(())
}

/// Remove expired files, then the oldest beyond `max_files`. Returns how many were removed.
fn prune(dir: &Path, max_files: usize, retention: Duration, now: SystemTime, protected: &[String]) -> usize {
    let Ok(rd) = fs::read_dir(dir) else { return 0 };
    let mut keep: Vec<(SystemTime, String)> = Vec::new();
    let mut pruned = 0;
    for e in rd.flatten() {
        let Some(name) = e.file_name().to_str().map(str::to_owned) else { continue };
        if !is_our_file_name(&name) {
            continue;
        }
        // symlink_metadata: a symlink or directory with our name is not ours to delete
        let Ok(md) = fs::symlink_metadata(e.path()) else { continue };
        if !md.file_type().is_file() {
            continue;
        }
        if protected.contains(&name) {
            // written by this very call: never pruned by it, whatever the clock says
            continue;
        }
        let mtime = md.modified().unwrap_or(now);
        if now.duration_since(mtime).is_ok_and(|age| age > retention) {
            if fs::remove_file(e.path()).is_ok() {
                pruned += 1;
            }
        } else {
            keep.push((mtime, name));
        }
    }
    // files written by this call are not in `keep`, so they count against the cap
    let room = max_files.saturating_sub(protected.len());
    if keep.len() > room {
        keep.sort();
        for (_, name) in keep.drain(..keep.len() - room) {
            if fs::remove_file(dir.join(name)).is_ok() {
                pruned += 1;
            }
        }
    }
    pruned
}

/// Write each proposal that has no file yet, then prune. Never fails the caller: problems are
/// counted in the report.
pub fn write_proposals(
    dir: &Path,
    proposals: &[&Proposal],
    date: &str,
    max_files: usize,
    retention: Duration,
    now: SystemTime,
) -> SinkReport {
    let mut r = SinkReport::default();
    if prepare_dir(dir).is_err() {
        r.failed = proposals.len();
        return r;
    }
    // Expire first: a recurring finding whose file has aged out is then rewritten fresh in
    // this same call instead of being reported as "already there" and pruned after.
    r.pruned = prune(dir, max_files, retention, now, &[]);
    let mut written: Vec<String> = Vec::new();
    for p in proposals {
        let Some(name) = file_name(p) else {
            r.failed += 1;
            continue;
        };
        let path = dir.join(&name);
        match fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                if f.write_all(render_proposal(p, date).as_bytes()).is_ok() {
                    r.written += 1;
                    written.push(name);
                } else {
                    drop(f);
                    let _ = fs::remove_file(&path);
                    r.failed += 1;
                }
            }
            Err(e) if e.kind() == ErrorKind::AlreadyExists => r.existing += 1,
            Err(_) => r.failed += 1,
        }
    }
    r.pruned += prune(dir, max_files, retention, now, &written);
    r
}

#[cfg(test)]
mod tests {
    use super::*;

    fn prop(category: &str, hash: &str, summary: &str) -> Proposal {
        Proposal {
            category: category.into(),
            node_ids: vec!["n1".into()],
            summary: summary.into(),
            short_hash: hash.into(),
            branch: String::new(),
            path: String::new(),
        }
    }

    fn hash(i: usize) -> String {
        format!("{i:012x}")
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> =
            fs::read_dir(dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        v.sort();
        v
    }

    fn set_age(path: &Path, age: Duration) {
        let f = fs::OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(SystemTime::now() - age).unwrap();
    }

    #[test]
    fn default_directory_is_beside_the_database() {
        assert_eq!(default_dir(Some("/data/farga.db")), PathBuf::from("/data/optimizer/proposals"));
        assert_eq!(default_dir(None), PathBuf::from("optimizer/proposals"));
        assert_eq!(default_dir(Some("  ")), PathBuf::from("optimizer/proposals"));
    }

    #[test]
    fn file_names_come_only_from_a_valid_category_and_hex_hash() {
        assert_eq!(file_name(&prop("stale_content", "0123456789ab", "x")).unwrap(), "stale-content-0123456789ab.md");
        for (c, h) in [
            ("../x", "0123456789ab"),
            ("pattern/../../etc", "0123456789ab"),
            ("pattern", "../../etc/pwd"),
            ("pattern", "0123456789AB"),
            ("pattern", "0123456789a"),
            ("pattern", "0123456789abc"),
            ("", "0123456789ab"),
            ("pattern", ""),
        ] {
            assert!(file_name(&prop(c, h, "x")).is_none(), "{c:?} {h:?}");
        }
        assert!(is_our_file_name("fondament-candidate-0123456789ab.md"));
        for n in ["notes.md", "pattern-0123456789ab.txt", "pattern-0123456789ab", "x-0123456789ab.md", "pattern-xyz.md", ".md", "../pattern-0123456789ab.md"] {
            assert!(!is_our_file_name(n), "{n}");
        }
    }

    #[test]
    fn writes_sanitised_content_once_and_never_overwrites() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("optimizer/proposals");
        let p = prop("pattern", &hash(1), "first wording");
        let r = write_proposals(&dir, &[&p], "2026-01-01", 100, RETENTION, SystemTime::now());
        assert_eq!((r.written, r.existing, r.failed), (1, 0, 0));
        let text = fs::read_to_string(dir.join(file_name(&p).unwrap())).unwrap();
        assert!(text.contains("first wording") && text.contains("2026-01-01") && text.contains("`n1`"));
        // next sweep, same finding, new wording: first one stays
        let p2 = prop("pattern", &hash(1), "second wording");
        let r = write_proposals(&dir, &[&p2], "2026-01-02", 100, RETENTION, SystemTime::now());
        assert_eq!((r.written, r.existing, r.failed), (0, 1, 0));
        assert!(fs::read_to_string(dir.join(file_name(&p).unwrap())).unwrap().contains("first wording"));
        assert_eq!(names(&dir).len(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn a_planted_symlink_is_not_followed() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("p");
        fs::create_dir_all(&dir).unwrap();
        let victim = d.path().join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        let p = prop("pattern", &hash(2), "x");
        std::os::unix::fs::symlink(&victim, dir.join(file_name(&p).unwrap())).unwrap();
        let r = write_proposals(&dir, &[&p], "2026-01-01", 100, RETENTION, SystemTime::now());
        assert_eq!((r.written, r.existing), (0, 1));
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
        // a symlinked directory is refused outright
        let link = d.path().join("link");
        std::os::unix::fs::symlink(d.path(), &link).unwrap();
        let r = write_proposals(&link, &[&prop("pattern", &hash(3), "x")], "2026-01-01", 100, RETENTION, SystemTime::now());
        assert_eq!((r.written, r.failed), (0, 1));
        assert!(!d.path().join(file_name(&prop("pattern", &hash(3), "x")).unwrap()).exists());
    }

    #[test]
    fn invalid_proposals_are_counted_not_written() {
        let d = tempfile::tempdir().unwrap();
        let bad = prop("../../evil", "0123456789ab", "x");
        let r = write_proposals(d.path(), &[&bad], "2026-01-01", 100, RETENTION, SystemTime::now());
        assert_eq!((r.written, r.failed), (0, 1));
        assert!(names(d.path()).is_empty());
    }

    #[test]
    fn file_cap_prunes_the_oldest_first() {
        let d = tempfile::tempdir().unwrap();
        let ps: Vec<Proposal> = (0..5).map(|i| prop("pattern", &hash(i), "x")).collect();
        for (i, p) in ps.iter().enumerate() {
            write_proposals(d.path(), &[p], "2026-01-01", 100, RETENTION, SystemTime::now());
            set_age(&d.path().join(file_name(p).unwrap()), Duration::from_secs(3600 * (10 - i as u64)));
        }
        let r = write_proposals(d.path(), &[], "2026-01-01", 3, RETENTION, SystemTime::now());
        assert_eq!(r.pruned, 2);
        let left = names(d.path());
        assert_eq!(left, vec![file_name(&ps[2]).unwrap(), file_name(&ps[3]).unwrap(), file_name(&ps[4]).unwrap()]);
    }

    #[test]
    fn an_expired_recurring_finding_is_rewritten_fresh_in_the_same_call() {
        let d = tempfile::tempdir().unwrap();
        let p = prop("pattern", &hash(1), "again");
        write_proposals(d.path(), &[&p], "2026-01-01", 100, RETENTION, SystemTime::now());
        set_age(&d.path().join(file_name(&p).unwrap()), RETENTION + Duration::from_secs(60));
        let r = write_proposals(d.path(), &[&p], "2026-02-05", 100, RETENTION, SystemTime::now());
        assert_eq!((r.written, r.existing, r.pruned), (1, 0, 1));
        assert!(fs::read_to_string(d.path().join(file_name(&p).unwrap())).unwrap().contains("2026-02-05"));
    }

    #[test]
    fn files_written_by_the_call_survive_the_cap_even_with_older_clocks() {
        let d = tempfile::tempdir().unwrap();
        let old: Vec<Proposal> = (0..3).map(|i| prop("pattern", &hash(i), "x")).collect();
        for p in &old {
            write_proposals(d.path(), &[p], "2026-01-01", 100, RETENTION, SystemTime::now());
        }
        // a clock far in the past makes every existing file look newer than the new one
        let fresh = prop("conflict", &hash(9), "x");
        let r = write_proposals(d.path(), &[&fresh], "2026-01-01", 2, RETENTION, SystemTime::now() - Duration::from_secs(7200));
        assert_eq!(r.written, 1);
        let left = names(d.path());
        assert_eq!(left.len(), 2);
        assert!(left.contains(&file_name(&fresh).unwrap()));
    }

    #[test]
    fn retention_removes_old_files_only() {
        let d = tempfile::tempdir().unwrap();
        let old = prop("pattern", &hash(1), "x");
        let fresh = prop("conflict", &hash(2), "x");
        write_proposals(d.path(), &[&old, &fresh], "2026-01-01", 100, RETENTION, SystemTime::now());
        set_age(&d.path().join(file_name(&old).unwrap()), RETENTION + Duration::from_secs(60));
        set_age(&d.path().join(file_name(&fresh).unwrap()), RETENTION - Duration::from_secs(3600));
        let r = write_proposals(d.path(), &[], "2026-01-01", 100, RETENTION, SystemTime::now());
        assert_eq!(r.pruned, 1);
        assert_eq!(names(d.path()), vec![file_name(&fresh).unwrap()]);
    }

    #[cfg(unix)]
    #[test]
    fn pruning_never_touches_foreign_files_symlinks_or_directories() {
        let d = tempfile::tempdir().unwrap();
        let dir = d.path().join("p");
        fs::create_dir_all(&dir).unwrap();
        let victim = d.path().join("victim.txt");
        fs::write(&victim, "keep me").unwrap();
        // foreign file, old
        fs::write(dir.join("notes.md"), "mine").unwrap();
        set_age(&dir.join("notes.md"), RETENTION + Duration::from_secs(1000));
        // our-looking name that is a symlink, and one that is a directory
        let s = file_name(&prop("pattern", &hash(1), "x")).unwrap();
        std::os::unix::fs::symlink(&victim, dir.join(&s)).unwrap();
        let dname = file_name(&prop("pattern", &hash(2), "x")).unwrap();
        fs::create_dir(dir.join(&dname)).unwrap();
        let r = write_proposals(&dir, &[], "2026-01-01", 0, Duration::from_secs(1), SystemTime::now() + Duration::from_secs(3600));
        assert_eq!(r.pruned, 0);
        assert_eq!(fs::read_to_string(&victim).unwrap(), "keep me");
        assert!(dir.join("notes.md").exists() && dir.join(&dname).is_dir());
        assert!(fs::symlink_metadata(dir.join(&s)).unwrap().file_type().is_symlink());
    }
}
