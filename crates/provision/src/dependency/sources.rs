//! Materialize source dependencies before project and HPC discovery.
//! Only the project lock holder may publish a new copy.
use easypp_core::{
    generated,
    project_config::{self, MANAGED_SOURCES, SourceDependency, Sources},
    ui,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Error};
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

const RECORD: &str = ".easypp-source.json";
const JOURNAL: &str = ".pending.json";
const SCRATCH: &str = ".update-";

#[derive(Deserialize, Serialize, PartialEq)]
pub struct Record {
    source: SourceDependency,
    commit: Option<String>,
    sha256: String,
}

#[derive(PartialEq, Eq, Clone, Copy)]
pub enum Mode {
    Install,
    Check,
    // Doctor has no writer lock and must not recover an interrupted update.
    Inspect,
    // A worker must use the frozen copy even if the submitting checkout
    // has changed or isn't mounted on the compute node.
    Snapshot,
}

impl Mode {
    pub fn for_build(provision: bool) -> Self {
        if provision {
            Self::Install
        } else {
            Self::Check
        }
    }
}

fn checkout(root: &Path, dest: &Path, source: &SourceDependency) -> io::Result<String> {
    let url = source.git.as_deref().unwrap();
    let local;
    let url = if url.starts_with("https://") || url.starts_with("file://") {
        url
    } else {
        local = root.join(url).canonicalize()?;
        local
            .to_str()
            .ok_or_else(|| Error::other("non-UTF-8 Git repository path"))?
    };
    let reference = match &source.tag {
        Some(tag) => format!("refs/tags/{tag}"),
        None => source.rev.clone().unwrap(),
    };
    let depth = NonZeroU32::new(1).unwrap();
    let (mut checkout, _) = gix::prepare_clone(url, dest)
        .map_err(|e| Error::other(format!("git clone failed: {e}")))?
        .with_in_memory_config_overrides([
            "protocol.allow=never",
            "protocol.https.allow=always",
            "protocol.file.allow=always",
        ])
        .with_shallow(gix::remote::fetch::Shallow::DepthAtRemote(depth))
        .with_revision(Some(reference))
        .map_err(|e| Error::other(format!("git fetch failed: {e}")))?
        .fetch_then_checkout(gix::progress::Discard, &AtomicBool::new(false))
        .map_err(|e| Error::other(format!("git fetch failed: {e}")))?;
    let commit = checkout
        .repo()
        .head_commit()
        .map_err(|e| Error::other(format!("git rev-parse failed: {e}")))?
        .id
        .to_string();
    verify_commit(source, Some(&commit))?;
    let (_, outcome) = checkout
        .main_worktree(gix::progress::Discard, &AtomicBool::new(false))
        .map_err(|e| Error::other(format!("git checkout failed: {e}")))?;
    if let Some(err) = outcome.errors.first() {
        return Err(Error::other(format!(
            "git checkout failed: {}: {}",
            err.path, err.error
        )));
    }
    Ok(commit)
}

// The default mirrors easypp_core::source::thirdparty_files. A published
// copy is checked in full, including any unexpected files.
fn selected(files: Option<&BTreeSet<String>>, name: &str, directory: bool) -> bool {
    match files {
        None => name != RECORD,
        Some(names) if names.is_empty() => {
            !name.starts_with('.') && (!directory || matches!(name, "include" | "src" | "source"))
        }
        Some(names) => name == project_config::FILE || names.contains(name),
    }
}

fn tree(
    root: &Path,
    selection: Option<&BTreeSet<String>>,
    copy: Option<&Path>,
) -> io::Result<String> {
    let mut pending = vec![PathBuf::new()];
    let mut hashes = BTreeMap::new();
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(root.join(&dir))? {
            let entry = entry?;
            let name = entry
                .file_name()
                .into_string()
                .map_err(|_| Error::other("expected UTF-8 filenames"))?;
            let kind = entry.file_type()?;
            if dir.as_os_str().is_empty() && !selected(selection, &name, kind.is_dir()) {
                continue;
            }
            let path = dir.join(&name);
            // Resolve nested manifests ourselves. A library's own working cache
            // can contain stale or unrelated checkouts, even during an update.
            if selection.is_some() && path == Path::new(MANAGED_SOURCES) {
                continue;
            }
            if name.eq_ignore_ascii_case(".git") || (!kind.is_dir() && !kind.is_file()) {
                return Err(Error::other(format!(
                    "unsupported dependency entry {}",
                    path.display()
                )));
            }
            if kind.is_dir() {
                if let Some(dest) = copy {
                    fs::create_dir(dest.join(&path))?;
                }
                hashes.insert(path.clone(), None);
                pending.push(path);
            } else {
                let input = entry.path();
                let digest = if let Some(dest) = copy {
                    let output = dest.join(&path);
                    fs::copy(input, &output)?;
                    generated::digest(&output)?
                } else {
                    generated::digest(&input)?
                };
                hashes.insert(path, Some(digest));
            }
        }
    }
    if let Some(files) = selection {
        for file in files {
            if !hashes.contains_key(Path::new(file)) {
                return Err(Error::other(format!("missing dependency input {file}")));
            }
        }
    }
    if !hashes.values().any(Option::is_some) {
        return Err(Error::other("no dependency files found"));
    }
    Ok(format!(
        "{:x}",
        Sha256::digest(serde_json::to_vec(&hashes)?)
    ))
}

fn verify_commit(source: &SourceDependency, commit: Option<&str>) -> io::Result<()> {
    // A path override can retain a Git pin in the manifest, but it describes
    // a working tree and therefore has no resolved Git commit.
    match (source.path.as_ref(), commit) {
        (Some(_), None) => Ok(()),
        (None, Some(id)) if source.git.is_some() && project_config::is_commit_id(id) => {
            if let Some(rev) = &source.rev
                && !id.eq_ignore_ascii_case(rev)
            {
                return Err(Error::other(format!("expected commit {rev}, found {id}")));
            }
            Ok(())
        }
        _ => Err(Error::other("invalid commit for source dependency")),
    }
}

fn read_record(dest: &Path) -> io::Result<Record> {
    let record: Record = serde_json::from_str(&generated::read_text(&dest.join(RECORD))?)?;
    verify_commit(&record.source, record.commit.as_deref())?;
    Ok(record)
}

fn verified_copy(dest: &Path) -> io::Result<Record> {
    let saved = read_record(dest)
        .map_err(|e| Error::other(format!("cannot verify {}: {e}", dest.display())))?;
    if tree(dest, None, None)? != saved.sha256 {
        return Err(Error::other(format!(
            "modified dependency at {}. Move it aside and run easypp deps install",
            dest.display()
        )));
    }
    Ok(saved)
}

struct Update {
    scratch: tempfile::TempDir,
    name: String,
    pending: Pending,
}

fn prepare_one(
    root: &Path,
    name: &str,
    source: &SourceDependency,
    mode: Mode,
) -> io::Result<Option<Update>> {
    let cache = root.join(MANAGED_SOURCES);
    let dest = cache.join(name);
    let exists = generated::directory_exists(&dest)?;
    let local = source.path.as_ref().map(|p| root.join(p));
    if exists {
        let saved = verified_copy(&dest)?;
        if &saved.source == source
            && (mode == Mode::Snapshot
                || match &local {
                    None => true,
                    Some(dir) => tree(dir, Some(&source.files), None)? == saved.sha256,
                })
        {
            return Ok(None);
        }
    }
    if mode != Mode::Install {
        return Err(Error::other(
            "source dependency missing or out of date. Run easypp deps install",
        ));
    }

    generated::ensure_ignored_directory(&cache)?;
    let scratch = tempfile::Builder::new()
        .prefix(SCRATCH)
        .tempdir_in(&cache)?;
    let stage = scratch.path().join("new");
    fs::create_dir(&stage)?;
    let mut commit = None;
    let repo;
    let input = if let Some(path) = local {
        ui::status("Copying", name);
        let path = path.canonicalize()?;
        if cache.starts_with(&path) || path.starts_with(&cache) {
            return Err(Error::other(
                "a dependency path cannot contain or be inside its cache",
            ));
        }
        path
    } else {
        ui::status("Fetching", name);
        repo = tempfile::tempdir_in(&cache)?;
        commit = Some(checkout(root, repo.path(), source)?);
        repo.path().to_owned()
    };
    let sha256 = tree(&input, Some(&source.files), Some(&stage))?;
    let record = Record {
        source: source.clone(),
        commit,
        sha256,
    };
    fs::write(stage.join(RECORD), serde_json::to_vec(&record)?)?;

    Ok(Some(Update {
        name: name.to_owned(),
        pending: Pending {
            scratch: scratch
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            record,
            existed: exists,
        },
        scratch,
    }))
}

#[derive(Deserialize, Serialize)]
struct Pending {
    scratch: String,
    record: Record,
    existed: bool,
}

// The presence of new/ and old/ tells us which renames actually happened,
// even if an earlier rollback was itself interrupted. Validate the entire
// plan before moving anything. Never accept arbitrary paths from the journal.
fn recover(cache: &Path, mode: Mode) -> io::Result<()> {
    let journal = cache.join(JOURNAL);
    let text = match generated::read_text(&journal) {
        Ok(text) => text,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(e) => return Err(e),
    };
    if mode == Mode::Inspect {
        return Err(Error::other(
            "interrupted dependency update. Run easypp build to recover",
        ));
    }
    let pending: BTreeMap<String, Pending> = serde_json::from_str(&text)?;
    let mut moves = Vec::new();
    let mut directories = BTreeSet::new();
    for (name, entry) in pending {
        let scratch = cache.join(&entry.scratch);
        if !project_config::is_source_name(&name)
            || !entry
                .scratch
                .strip_prefix(SCRATCH)
                .is_some_and(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_alphanumeric()))
            || !directories.insert(scratch.clone())
            || !generated::directory_exists(&scratch)?
        {
            return Err(Error::other("invalid dependency recovery path"));
        }
        let dest = cache.join(name);
        let new = scratch.join("new");
        let old = scratch.join("old");
        let installed = !generated::directory_exists(&new)?;
        let current = if installed { &dest } else { &new };
        if !generated::directory_exists(current)? || verified_copy(current)? != entry.record {
            return Err(Error::other(format!(
                "unexpected dependency at {}",
                current.display()
            )));
        }
        let backup = generated::directory_exists(&old)?;
        if (installed || backup) && backup != entry.existed {
            return Err(Error::other(format!(
                "unexpected backup state for {}",
                dest.display()
            )));
        }
        if installed {
            moves.push((dest.clone(), new));
        }
        if backup {
            if !installed && generated::directory_exists(&dest)? {
                return Err(Error::other(format!(
                    "cannot restore over {}",
                    dest.display()
                )));
            }
            verified_copy(&old)?;
            moves.push((old, dest));
        }
    }
    for (from, to) in moves {
        fs::rename(from, to)?;
    }
    generated::remove_file(&journal)?;
    for scratch in directories {
        let _ = fs::remove_dir_all(scratch.join("new"));
        let _ = fs::remove_dir(scratch);
    }
    Ok(())
}

// Removing the journal commits the entire graph. Until then all old copies
// and all unpublished replacements must survive a process interruption.
fn publish(cache: &Path, updates: Vec<Update>) -> io::Result<()> {
    if updates.is_empty() {
        return Ok(());
    }
    let journal = cache.join(JOURNAL);
    let pending: BTreeMap<_, _> = updates.iter().map(|u| (&u.name, &u.pending)).collect();
    generated::publish_bytes(&journal, &serde_json::to_vec(&pending)?, false)?;
    let publish_all = || {
        for update in &updates {
            let scratch = update.scratch.path();
            let dest = cache.join(&update.name);
            if update.pending.existed {
                fs::rename(&dest, scratch.join("old"))?;
            }
            fs::rename(scratch.join("new"), dest)?;
        }
        generated::remove_file(&journal)
    };
    if let Err(error) = publish_all() {
        for update in updates {
            let _ = update.scratch.keep();
        }
        if let Err(rollback) = recover(cache, Mode::Install) {
            return Err(Error::other(format!(
                "cannot publish dependencies: {error}. Cannot restore previous copies: {rollback}"
            )));
        }
        return Err(error);
    }
    Ok(())
}

pub fn prepare(
    root: &Path,
    sources: Sources<'_>,
    mode: Mode,
) -> Result<project_config::Configuration, String> {
    let cache = root.join(MANAGED_SOURCES);
    if !sources.is_empty()
        && mode != Mode::Snapshot
        && generated::directory_exists(&cache).map_err(|e| e.to_string())?
    {
        recover(&cache, mode).map_err(|e| format!("cannot recover source dependencies: {e}"))?;
    }
    let mut pending = Vec::new();
    let config = sources.resolve(|name, source| {
        let update = prepare_one(root, name, source, mode).map_err(|e| {
            let location = source
                .path
                .as_ref()
                .map(|p| format!(" ({})", p.display()))
                .unwrap_or_default();
            format!("easypp.conf: dependencies.{name}{location}: {e}")
        })?;
        Ok(update.map(|update| {
            let stage = update.scratch.path().join("new");
            pending.push(update);
            stage
        }))
    })?;
    publish(&cache, pending).map_err(|e| e.to_string())?;
    Ok(config)
}

pub fn records(root: &Path) -> Result<BTreeMap<String, Record>, String> {
    project_config::read_with_libraries(root, true)?
        .dependencies
        .into_keys()
        .map(|name| {
            let record = read_record(&root.join(MANAGED_SOURCES).join(&name))
                .map_err(|e| format!("cannot read source dependency {name}: {e}"))?;
            Ok((name, record))
        })
        .collect()
}

#[test]
fn failed_publish_restores_all_previous_copies() {
    let root = tempfile::tempdir().unwrap();
    let input = root.path().join("input");
    fs::create_dir(&input).unwrap();
    let source = SourceDependency {
        path: Some(input.clone()),
        git: None,
        tag: None,
        rev: None,
        files: BTreeSet::new(),
    };
    let cache = root.path().join(MANAGED_SOURCES);
    let stage = |name| {
        prepare_one(root.path(), name, &source, Mode::Install)
            .unwrap()
            .unwrap()
    };
    fs::write(input.join("value"), "old").unwrap();
    publish(&cache, vec![stage("existing")]).unwrap();
    fs::write(input.join("value"), "new").unwrap();
    let mut broken = stage("broken");
    // Its previous directory is missing, so the final backup rename fails.
    broken.pending.existed = true;
    assert!(publish(&cache, vec![stage("existing"), stage("fresh"), broken]).is_err());
    assert!(!cache.join("fresh").exists());
    assert!(!cache.join(JOURNAL).exists());
    assert_eq!(
        fs::read_to_string(cache.join("existing/value")).unwrap(),
        "old"
    );
}
