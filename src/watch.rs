//! `easypp watch`: keeps `compile_commands.json` at the project root in step
//! with `src/`, so the editor's language server always knows every file and
//! its flags (new libraries, new files, new system libraries). For Qt
//! projects it also runs moc, uic and rcc, so generated headers such as
//! `ui_form.h` exist as soon as the `.ui` file is saved. It also builds the
//! compiled interfaces needed by C++ module imports.
//!
//! It watches `src/` and the other inputs with `notify`. After a change it lists
//! `src/` with modification times and sizes, and when anything was added, removed
//! or edited it rediscovers the project and rewrites the file, but only if its
//! content changed.

use easypp_build::{builder, project};
use easypp_core::{layout::walk_all, options::Options, process, project_config, ui};
use easypp_deps::dependency::{self, sources};
use std::collections::{BTreeMap, BTreeSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{ExitCode, Stdio};
use std::sync::mpsc;
use std::time::{Duration, SystemTime};

const INTERVAL: Duration = Duration::from_millis(500);

type Listing = Vec<(PathBuf, Option<SystemTime>, u64)>;

/// Toolchain discovery caches process-wide settings. Start each profile from
/// the original shell so dropping an assignment also removes its effect.
pub fn supervise(explicit: Option<&Path>) -> Result<ExitCode, String> {
    let current = std::env::current_dir().map_err(|e| e.to_string())?;
    let root = easypp_core::layout::find_root(&current)?;
    let default = root.join(".env");
    let stamps = || [Some(default.as_path()), explicit].map(process::file_stamp);
    let mut first = true;
    loop {
        let before = stamps();
        let mut worker = match crate::invocation_env::watch_command(&root, explicit) {
            Ok(mut command) => Some(
                command
                    .stdin(Stdio::piped())
                    .spawn()
                    .map_err(|e| format!("cannot start watch: {e}"))?,
            ),
            Err(error) if !first => {
                ui::error(&error);
                None
            }
            Err(error) => return Err(error),
        };
        while stamps() == before {
            if let Some(child) = &mut worker
                && let Some(status) = child.try_wait().map_err(|e| e.to_string())?
            {
                // A valid assignment may still contain invalid compiler flags.
                if first || status.code() != Some(1) {
                    return Ok(process::exit_code(status));
                }
                ui::status("Waiting", "edit the environment files to retry");
                worker = None;
            }
            std::thread::sleep(INTERVAL);
        }
        if let Some(mut child) = worker {
            // wait closes stdin first. Finish any active refresh before starting another.
            child.wait().map_err(|e| e.to_string())?;
        }
        first = false;
    }
}

enum Wake {
    Change,
    Stop,
}

pub fn run(root: &Path, opts: &mut Options, requested: Option<&str>) {
    let (sender, events) = mpsc::channel();
    // EOF also stops us if an editor terminates the supervisor.
    let shutdown = sender.clone();
    std::thread::spawn(move || {
        let _ = std::io::stdin().read(&mut [0]);
        let _ = shutdown.send(Wake::Stop);
    });
    let changed = sender;
    let mut watcher: Option<Box<dyn notify::Watcher>> =
        match notify::recommended_watcher(move |_| {
            let _ = changed.send(Wake::Change);
        }) {
            Ok(watcher) => Some(Box::new(watcher)),
            Err(e) => {
                ui::error(&format!("cannot watch for file changes: {e}"));
                None
            }
        };
    let mut watched = BTreeMap::new();
    ui::status(
        "Watching",
        &format!("{}/src (Ctrl+C to stop)", root.display()),
    );
    let mut last: Option<Listing> = None;
    let mut inputs = BTreeSet::from([PathBuf::from(project::GENERATOR_SCRIPT)]);
    loop {
        if let Some(inner) = watcher.as_mut()
            && let Err(e) = watch_inputs(inner.as_mut(), &mut watched, root, opts, &inputs)
        {
            ui::error(&format!("cannot watch for file changes: {e}"));
            watcher = None;
        }
        let mut now = listing(Path::new("src"));
        for path in inputs
            .iter()
            .cloned()
            .chain([PathBuf::from(project_config::FILE)])
            .chain(dependency::watch_inputs(root, opts))
            .chain(easypp_deps::system::watched_packages(opts.cross.as_ref()))
        {
            if let Ok((meta, changed)) = process::input_metadata(&path) {
                now.push((path, Some(changed), meta.len()));
            }
        }
        if last.as_ref() != Some(&now) {
            match opts.lock_project(root) {
                Ok(()) => {
                    if let Err(e) = project_config::select_environment(root, requested, false)
                        .and_then(|name| {
                            opts.environment = name;
                            regenerate(root, opts, last.is_none(), &mut inputs)
                        })
                    {
                        ui::error(&e);
                    }
                    opts.release_project();
                }
                Err(e) => ui::error(&e),
            }
            last = Some(now);
        }
        if watcher.is_none() {
            if matches!(events.recv_timeout(INTERVAL), Ok(Wake::Stop)) {
                return;
            }
            continue;
        }
        match events.recv() {
            Ok(Wake::Change) => {}
            _ => return,
        }
        // Gather the rest of a save or a branch switch, for at most 100 ms.
        let deadline = std::time::Instant::now() + Duration::from_millis(100);
        while let Some(left) = deadline.checked_duration_since(std::time::Instant::now()) {
            match events.recv_timeout(left) {
                Ok(Wake::Change) => {}
                Err(mpsc::RecvTimeoutError::Timeout) => break,
                _ => return,
            }
        }
    }
}

/// Watch `src/` and every input the listing compares, including inputs that do
/// not exist yet, through the nearest folder that does.
fn watch_inputs(
    watcher: &mut dyn notify::Watcher,
    watched: &mut BTreeMap<PathBuf, notify::RecursiveMode>,
    root: &Path,
    opts: &Options,
    inputs: &BTreeSet<PathBuf>,
) -> notify::Result<()> {
    use notify::RecursiveMode::{NonRecursive, Recursive};
    let mut watch = |path: &Path, mode| -> notify::Result<()> {
        let mut dir = path;
        while !dir.is_dir() {
            dir = match dir.parent() {
                Some(parent) if !parent.as_os_str().is_empty() => parent,
                _ => Path::new("."),
            };
        }
        let mode = if dir == path { mode } else { NonRecursive };
        if watched.get(dir) != Some(&Recursive)
            && watched.insert(dir.to_owned(), mode) != Some(mode)
        {
            watcher.watch(dir, mode)?;
        }
        // Changes to a linked folder or file show up in its target.
        for link in [dir, path] {
            if let Ok(target) = link.canonicalize()
                && std::path::absolute(link).is_ok_and(|link| link != target)
            {
                let target = if target.is_dir() {
                    target
                } else {
                    target.parent().unwrap_or(&target).to_owned()
                };
                if watched.get(&target) != Some(&Recursive)
                    && watched.insert(target.clone(), mode) != Some(mode)
                {
                    watcher.watch(&target, mode)?;
                }
            }
        }
        Ok(())
    };
    watch(Path::new("src"), Recursive)?;
    for path in inputs
        .iter()
        .map(PathBuf::as_path)
        .chain([Path::new(project_config::FILE)])
        .chain([root])
    {
        watch(path, NonRecursive)?;
    }
    for path in dependency::watch_inputs(root, opts) {
        watch(&path, Recursive)?;
    }
    let dirs = match opts.cross.as_ref() {
        Some(target) => target.pkg_config_dirs(),
        None => {
            let mut paths: Vec<_> = dependency::pkg_config_dirs().collect();
            paths.extend(
                std::env::var_os("PKG_CONFIG_PATH")
                    .iter()
                    .flat_map(std::env::split_paths),
            );
            if let Some(extra) = std::env::var_os("PKG_CONFIG_LIBDIR") {
                paths.extend(std::env::split_paths(&extra));
            }
            paths
        }
    };
    for dir in dirs {
        watch(&dir, NonRecursive)?;
    }
    Ok(())
}

fn regenerate(
    root: &Path,
    opts: &Options,
    first: bool,
    inputs: &mut BTreeSet<PathBuf>,
) -> Result<(), String> {
    dependency::configure(root, opts, false)?;
    // Do not mix new compile rules with an old copy of a source dependency.
    sources::prepare(
        root,
        project_config::Sources::new(root)?,
        sources::Mode::Check,
    )?;
    let project = project::load_selected(
        root,
        opts,
        &project::BuildSelection::USERSPACE,
        project::Generation::Watch(inputs),
    )?;
    inputs.extend(project.response_files(opts, project.targets()).into_keys());
    for binding in project.codegen_inputs().flat_map(|inputs| &inputs.soap) {
        let files =
            std::iter::once(binding.path()).chain(binding.imports().iter().map(PathBuf::as_path));
        inputs.extend(
            files
                .filter(|path| !path.starts_with("src"))
                .map(Path::to_owned),
        );
    }
    // Generated files go to build/, outside src/, so this cannot retrigger us.
    let plan = builder::BuildPlan::new(&project, opts);
    if let Err(e) = plan.generate() {
        ui::error(&e);
    }
    match plan.write_compile_commands()? {
        Some(entries) => ui::status(
            if first { "Wrote" } else { "Updated" },
            &format!("{} ({entries} files)", builder::COMPILE_DB),
        ),
        None if first => ui::status("Up to date", builder::COMPILE_DB),
        None => {}
    }
    Ok(())
}

/// Every file under `dir` with its modification time and size, sorted.
fn listing(dir: &Path) -> Listing {
    let mut files = Vec::new();
    walk_all(dir, |path, meta| {
        files.push((path, process::input_time(&meta).ok(), meta.len()));
    });
    files
}
