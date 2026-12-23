//! Installs build artifacts and shared data into a local prefix.
use crate::package;
use easypp_build::{
    builder,
    project::{Library, Project},
};
use easypp_core::{options::Options, source::Lang, ui};
use std::collections::BTreeMap;
use std::fmt::Write;
#[cfg(target_os = "linux")]
use std::fs::File;
use std::path::{Component, Path, PathBuf};

#[cfg(any(not(target_os = "linux"), test))]
mod folder;
#[cfg(any(target_os = "macos", all(test, target_os = "linux", not(miri))))]
mod macos;
#[cfg(not(target_os = "linux"))]
pub use folder::{Destination, uninstall};

#[cfg(target_os = "linux")]
mod transaction;
#[cfg(target_os = "linux")]
use transaction::{
    Installation::{Managed, Staged},
    Payload, install_into, permission_blocked, uninstall_from,
};

#[cfg(target_os = "linux")]
const LAUNCHER: &str = include_str!("launch.sh");
#[cfg(target_os = "linux")]
const SYSTEM_PREFIX: &str = "/usr/local";

#[cfg(target_os = "linux")]
fn home_prefix() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .map(|path| path.join("easypp"))
}

#[cfg(target_os = "linux")]
pub enum Destination {
    Default,
    Explicit(PathBuf),
    Staged { root: PathBuf, prefix: PathBuf },
}

#[cfg(target_os = "linux")]
impl Destination {
    pub fn resolve(prefix: Option<&Path>) -> Result<Self, String> {
        let prefix = prefix
            .map(|path| absolute_path(path, "--prefix"))
            .transpose()?;
        let Some(root) = std::env::var_os("DESTDIR").filter(|value| !value.is_empty()) else {
            return Ok(prefix.map_or(Self::Default, Self::Explicit));
        };
        let root = absolute_path(Path::new(&root), "DESTDIR")?;
        if root == Path::new("/") {
            return Err("DESTDIR must name a staging directory below /".into());
        }
        let prefix = prefix.as_deref().unwrap_or(Path::new(SYSTEM_PREFIX));
        Ok(Self::Staged {
            root,
            prefix: prefix.strip_prefix("/").unwrap().to_path_buf(),
        })
    }

    /// Stage into `root` without reading DESTDIR from the environment.
    pub fn staged(root: &Path, prefix: &Path) -> Result<Self, String> {
        let prefix = absolute_path(prefix, "--prefix")?;
        let root = absolute_path(root, "staging directory")?;
        Ok(Self::Staged {
            root,
            prefix: prefix.strip_prefix("/").unwrap().to_path_buf(),
        })
    }

    fn managed_prefixes(&self) -> impl Iterator<Item = PathBuf> {
        match self {
            Self::Default => [Some(PathBuf::from(SYSTEM_PREFIX)), home_prefix()],
            Self::Explicit(prefix) => [Some(prefix.clone()), None],
            Self::Staged { .. } => [None, None],
        }
        .into_iter()
        .flatten()
    }

    pub fn recover_pending(&self, lock: Option<&File>) -> Result<(), String> {
        let report = |path: &Path, error: std::io::Error| {
            format!("cannot recover installation in {}: {error}", path.display())
        };
        if let Self::Staged { root, prefix } = self {
            return transaction::recover_staged(lock, root, prefix)
                .map_err(|e| report(&root.join(prefix), e));
        }
        self.managed_prefixes().try_for_each(|prefix| {
            transaction::recover_pending(lock, &prefix).map_err(|e| report(&prefix, e))
        })
    }
}

fn absolute_path(path: &Path, name: &str) -> Result<PathBuf, String> {
    if !path.is_absolute() || path.components().any(|part| part == Component::ParentDir) {
        return Err(format!("{name} must be an absolute path without '..'"));
    }
    Ok(path.components().collect())
}

/// Install the artifacts from a completed build of all programs and libraries.
pub fn run(
    built: &builder::BuildResult<'_>,
    destination: &Destination,
    overwrite: bool,
    cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    let project = built.plan.project();
    let opts = built.plan.options();
    let mut files = BTreeMap::new();
    for program in &project.bins {
        let exe = builder::exe_path(opts, program);
        add_file(
            &mut files,
            Path::new("bin").join(exe.file_name().unwrap()),
            exe,
        )?;
    }
    let metadata = install_libraries(&built.plan, &mut files)?;
    #[cfg(windows)]
    folder::runtime_dlls(&built.plan, &mut files)?;
    #[cfg(target_os = "macos")]
    let _relocated = {
        let mut search = BTreeMap::new();
        for_each_binary(&built.plan, |path, flags| {
            search.insert(
                path,
                macos::search_dirs(easypp_core::toolchain::link_flags(), flags),
            );
        });
        macos::prepare(&mut files, &search, &opts.dir().join("bin"))?
    };
    let data = Path::new("data");
    match data.symlink_metadata() {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("cannot inspect data: {e}")),
        Ok(meta) if !meta.is_dir() => return Err("data/ must be a directory".into()),
        #[cfg(windows)]
        Ok(meta) if easypp_core::generated::is_reparse_point(&meta) => {
            return Err("data/ must be a real directory".into());
        }
        Ok(_) => package::walk(data, &|_| true, &mut |path, kind| {
            if !kind.is_file() {
                return Err(format!(
                    "cannot install {}: expected a regular file",
                    path.display()
                ));
            }
            let dest = data_destination(path.strip_prefix(data).unwrap());
            add_file(&mut files, dest, path)
        })?,
    }
    let generated = builder::generated_share(opts);
    for catalog in &project.gettext {
        let destination = Path::new("share").join(catalog.destination());
        let source = generated.join(catalog.destination());
        add_file(&mut files, destination, source)?;
    }
    if files.is_empty() && metadata.is_empty() {
        return Err("there are no programs, libraries, headers, or data files to install".into());
    }

    let prefix = destination.publish(built, &files, &metadata, overwrite, &cancelled)?;
    ui::status(
        "Installed",
        &format!(
            "{} file(s) to {}",
            files.len() + metadata.len(),
            prefix.display()
        ),
    );
    Ok(())
}

#[cfg(target_os = "linux")]
impl Destination {
    fn publish(
        &self,
        built: &builder::BuildResult<'_>,
        files: &BTreeMap<PathBuf, PathBuf>,
        metadata: &BTreeMap<PathBuf, String>,
        overwrite: bool,
        cancelled: &impl Fn() -> bool,
    ) -> Result<PathBuf, String> {
        let project = built.plan.project();
        let opts = built.plan.options();
        let root = canonical_project(&project.root)?;
        let owner = rustix::process::getuid().as_raw();

        let install = |prefix: &Path, installation, launcher: bool| {
            let payloads = files
                .iter()
                .map(|(dest, src)| (dest.as_path(), Payload::File(src)))
                .chain(
                    metadata
                        .iter()
                        .map(|(dest, text)| (dest.as_path(), Payload::Text(text))),
                )
                .chain(launcher.then_some((Path::new("launch.sh"), Payload::Launcher)));
            install_into(
                opts.project_lock(),
                prefix,
                installation,
                payloads,
                owner,
                overwrite,
                cancelled,
            )
        };
        let result = match self {
            Destination::Default => install(Path::new(SYSTEM_PREFIX), Managed(&root), false),
            Destination::Explicit(prefix) => install(prefix, Managed(&root), false),
            Destination::Staged { root, prefix } => install(prefix, Staged(root), false),
        };
        let prefix = match result {
            Ok(path) => path,
            Err(e) if matches!(self, Destination::Default) && permission_blocked(&e) => {
                ui::warn(&format!("{e}; installing in ~/easypp"));
                let home =
                    home_prefix().ok_or("set HOME to an absolute path to install in ~/easypp")?;
                let path = install(&home, Managed(&root), true).map_err(|e| e.to_string())?;
                if !project.bins.is_empty() {
                    ui::help(
                        "run ~/easypp/launch.sh (pass a program name if you have installed several)",
                    );
                }
                path
            }
            Err(e) => return Err(e.to_string()),
        };
        Ok(prefix)
    }
}

#[cfg(target_os = "linux")]
pub fn uninstall(
    root: &Path,
    destination: &Destination,
    lock: &File,
    cancelled: impl Fn() -> bool,
) -> Result<(), String> {
    if matches!(destination, Destination::Staged { .. }) {
        return Err("easypp uninstall requires an installed prefix. DESTDIR selects a packaging staging tree.".into());
    }
    let root = canonical_project(root)?;
    let owner = rustix::process::getuid().as_raw();
    let mut found = false;
    for prefix in destination.managed_prefixes() {
        let removal = uninstall_from(Some(lock), &prefix, &root, owner, &cancelled)
            .map_err(|e| format!("cannot uninstall from {}: {e}", prefix.display()))?;
        if let Some(count) = removal {
            found = true;
            ui::status(
                "Uninstalled",
                &format!("{} file(s) from {}", count.removed, prefix.display()),
            );
            if count.preserved > 0 {
                ui::warn(&format!(
                    "kept {} changed or protected file(s) in {}",
                    count.preserved,
                    prefix.display(),
                ));
            }
        }
    }
    if !found {
        ui::status("Uninstall", "no installation recorded for this project");
    }
    Ok(())
}

fn canonical_project(root: &Path) -> Result<PathBuf, String> {
    root.canonicalize()
        .map_err(|e| format!("cannot resolve project directory {}: {e}", root.display()))
}

fn add_file(
    files: &mut BTreeMap<PathBuf, PathBuf>,
    dest: PathBuf,
    source: PathBuf,
) -> Result<(), String> {
    use std::collections::btree_map::Entry;
    match files.entry(dest) {
        Entry::Occupied(entry) => Err(format!(
            "{} and {} would both install as {}",
            entry.get().display(),
            source.display(),
            entry.key().display()
        )),
        Entry::Vacant(entry) => {
            entry.insert(source);
            Ok(())
        }
    }
}

// Keep linker search paths local to the installed output that used them.
// Tests and unrelated targets must not supply fallback SDK directories.
#[cfg(any(windows, target_os = "macos"))]
fn for_each_binary(plan: &builder::BuildPlan<'_>, mut add: impl FnMut(PathBuf, &[String])) {
    let project = plan.project();
    for program in &project.bins {
        add(
            builder::exe_path(plan.options(), program),
            &program.build.link_flags,
        );
    }
    if plan.options().shared {
        for name in package::libraries(project) {
            if let Some(path) = plan.library_artifact(name) {
                add(path, &project.libs[name].build.link_flags);
            }
        }
    }
}

fn install_libraries(
    plan: &builder::BuildPlan<'_>,
    files: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<BTreeMap<PathBuf, String>, String> {
    let project = plan.project();
    let opts = plan.options();
    let mut metadata = BTreeMap::new();
    let packages = package::libraries(project);
    let Some(first) = packages.first() else {
        return Ok(metadata);
    };
    let namespace = package::project_name(project);
    let mut config = format!("if(TARGET {namespace}::{first})\n  return()\nendif()\n");
    package::cmake_dependencies(&mut config, project, &packages, opts.shared)?;
    let _ = writeln!(
        config,
        "get_filename_component(_easypp_prefix \"${{CMAKE_CURRENT_LIST_DIR}}/../../..\" ABSOLUTE)"
    );
    for name in project
        .lib_order
        .iter()
        .map(String::as_str)
        .filter(|name| packages.contains(name))
    {
        let lib = &project.libs[name];
        let path = plan.library_artifact(name);
        let import = plan.import_library(name);
        if let Some(import) = &import {
            add_file(
                files,
                Path::new("lib").join(import.file_name().unwrap()),
                import.clone(),
            )?;
        }
        let artifact = if let Some(path) = &path {
            let artifact = path.file_name().unwrap().to_str().unwrap();
            let dir = if import.is_some() { "bin" } else { "lib" };
            add_file(files, Path::new(dir).join(artifact), path.clone())?;
            let cpp = plan
                .archive_sources(name)
                .any(|src| Lang::of(src) == Some(Lang::Cpp));
            Some((artifact, if cpp { "CXX" } else { "C" }, import.as_deref()))
        } else {
            None
        };
        let include = Path::new("include").join(package::header_dir(lib));
        let (has_headers, modules) = install_headers(project, opts, lib, &include, files)?;
        let sanitizer = if artifact.is_some() && opts.sanitizers() {
            builder::native_sanitizer_flags(project.cuda.is_some())[0]
        } else {
            ""
        };
        let link = format!("-l{name}");
        let pc = package::pkg_config(
            project,
            lib,
            "prefix=${pcfiledir}/../..\nlibdir=${prefix}/lib\nincludedir=${prefix}/include",
            artifact.is_some().then_some(link.as_str()),
            sanitizer,
            opts.shared,
        );
        metadata.insert(Path::new("lib/pkgconfig").join(format!("{name}.pc")), pc);
        config.push_str(&installed_target(
            &namespace,
            lib,
            artifact,
            opts,
            has_headers,
            &include,
            &modules,
        ));
        if !sanitizer.is_empty() {
            let _ = writeln!(
                config,
                "target_link_options({namespace}::{name} INTERFACE {sanitizer})"
            );
        }
    }
    let _ = writeln!(config, "unset(_easypp_prefix)");
    let cmake_dir = Path::new("lib/cmake").join(&namespace);
    metadata.insert(cmake_dir.join(format!("{namespace}Config.cmake")), config);
    if let Some(version) = &project.version {
        metadata.insert(
            cmake_dir.join(format!("{namespace}ConfigVersion.cmake")),
            package::cmake_version_file(version),
        );
    }
    Ok(metadata)
}

fn install_headers(
    project: &Project,
    opts: &Options,
    lib: &Library,
    include: &Path,
    files: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<(bool, Vec<PathBuf>), String> {
    let bindings = builder::generated_binding_headers(opts, lib);
    let headers = package::headers(project, lib, |p| Ok(p.to_owned()), bindings)?;
    let has_headers = !headers.is_empty();
    for (relative, path) in headers {
        add_file(files, Path::new("include").join(relative), path)?;
    }
    let mut modules = Vec::new();
    for source in lib
        .build
        .sources
        .iter()
        .filter(|src| project.modules.provides(src))
    {
        let relative = source
            .strip_prefix(&lib.dir)
            .unwrap_or_else(|_| Path::new(source.file_name().unwrap()));
        let dest = include.join(relative);
        package::check_path(&dest)?;
        add_file(files, dest.clone(), source.clone())?;
        modules.push(dest);
    }
    Ok((has_headers, modules))
}

fn installed_target(
    namespace: &str,
    lib: &Library,
    artifact: Option<(&str, &str, Option<&Path>)>,
    opts: &Options,
    has_headers: bool,
    include: &Path,
    modules: &[PathBuf],
) -> String {
    let target = format!("{namespace}::{}", lib.name);
    let mut out = String::new();
    let kind = match (artifact, opts.shared) {
        (None, _) => "INTERFACE",
        (Some(_), true) => "SHARED",
        (Some(_), false) => "STATIC",
    };
    let _ = writeln!(out, "add_library({target} {kind} IMPORTED)");
    if let Some((artifact, language, import)) = artifact {
        let dir = if let Some(import) = import {
            let filename = import.file_name().unwrap().to_string_lossy();
            let _ = writeln!(
                out,
                "set_property(TARGET {target} PROPERTY IMPORTED_IMPLIB \"${{_easypp_prefix}}/lib/{filename}\")"
            );
            "bin"
        } else {
            "lib"
        };
        let _ = writeln!(
            out,
            "set_property(TARGET {target} PROPERTY IMPORTED_LOCATION \"${{_easypp_prefix}}/{dir}/{artifact}\")"
        );
        if !opts.shared {
            let _ = writeln!(
                out,
                "set_property(TARGET {target} PROPERTY IMPORTED_LINK_INTERFACE_LANGUAGES {language})"
            );
        }
    }
    let includes = package::include_dirs(lib, "${_easypp_prefix}/include");
    if has_headers {
        for dir in &includes {
            let _ = writeln!(
                out,
                "target_include_directories({target} INTERFACE \"{dir}\")"
            );
        }
    }
    package::abi_options(&mut out, &target, lib);
    let deps = package::link_dependencies(
        &mut out,
        &target,
        package::LinkScope::Interface,
        lib.public_libs().map(|dep| format!("{namespace}::{dep}")),
        lib.public_system(),
        |p| package::quoted(&p.to_string_lossy()),
    );
    if !opts.shared {
        package::link_dependencies(
            &mut out,
            &target,
            package::LinkScope::LinkOnly,
            lib.private_libs().map(|dep| format!("{namespace}::{dep}")),
            lib.private_system(),
            |p| package::quoted(&p.to_string_lossy()),
        );
    }
    if !modules.is_empty() {
        let module_dir = package::quoted_body(&include.to_string_lossy());
        let include_dir = &includes[0];
        let _ = writeln!(
            out,
            "set_target_properties({target} PROPERTIES\n  \
             IMPORTED_CXX_MODULES_COMPILE_FEATURES cxx_std_23\n  \
             IMPORTED_CXX_MODULES_INCLUDE_DIRECTORIES \"{include_dir}\"\n  \
             IMPORTED_CXX_MODULES_LINK_LIBRARIES \"{}\"\n)\n\
             target_compile_features({target} INTERFACE cxx_std_23)\n\
             target_sources({target} INTERFACE FILE_SET CXX_MODULES\n  \
             BASE_DIRS \"${{_easypp_prefix}}/{module_dir}\"\n  FILES",
            deps.join(";")
        );
        for module in modules {
            let _ = writeln!(
                out,
                "    \"${{_easypp_prefix}}/{}\"",
                package::quoted_body(&module.to_string_lossy())
            );
        }
        let _ = writeln!(out, ")");
    }
    out
}

/// A data/ directory mirrors share/. Recognize conventional top-level desktop
/// metadata and KDE's size-apps-name image filenames as well.
fn data_destination(path: &Path) -> PathBuf {
    let share = Path::new("share");
    if path.components().count() == 1
        && let Some(name) = path.to_str()
    {
        if name.ends_with(".desktop") {
            return share.join("applications").join(path);
        }
        if name.ends_with(".metainfo.xml") || name.ends_with(".appdata.xml") {
            return share.join("metainfo").join(path);
        }
        if let Some((size, icon)) = name.split_once("-apps-")
            && size.parse::<u32>().is_ok_and(|n| n > 0)
            && icon.ends_with(".png")
        {
            return share
                .join("icons/hicolor")
                .join(format!("{size}x{size}/apps"))
                .join(icon);
        }
    }
    share.join(path)
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::fs;
    use std::process::Command;

    #[test]
    #[cfg_attr(miri, ignore = "runs the installed shell launcher")]
    fn installs_launchable_files_and_xdg_data() {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let owner = rustix::process::getuid().as_raw();
        let prefix = dir.join("home with spaces/easypp");
        let program = dir.join("program");
        fs::write(
            &program,
            "#!/bin/sh\nprintf '%s\\n' \"$1\"\nIFS=: read -r share rest <<EOF\n$XDG_DATA_DIRS\nEOF\ncat \"$share/demo/asset\"\n",
        ).unwrap();
        let asset = dir.join("asset");
        fs::write(&asset, "installed data\n").unwrap();
        let files = [
            (Path::new("bin/demo"), Payload::File(&program)),
            (Path::new("share/demo/asset"), Payload::File(&asset)),
            (Path::new("launch.sh"), Payload::Launcher),
        ];
        install_into(None, &prefix, Managed(dir), files, owner, false, &|| false).unwrap();
        let output = Command::new(prefix.join("launch.sh"))
            .args(["demo", "argument with spaces"])
            .output()
            .unwrap();
        assert!(output.status.success(), "{:?}", output);
        assert_eq!(output.stdout, b"argument with spaces\ninstalled data\n");
    }

    #[test]
    #[cfg_attr(miri, ignore = "requires filesystem access outside Miri isolation")]
    fn installation_does_not_follow_directory_symlinks() {
        use std::os::unix::fs::symlink;

        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let owner = rustix::process::getuid().as_raw();
        let prefix = dir.join("install");
        let outside = dir.join("outside");
        fs::create_dir_all(prefix.join("bin")).unwrap();
        fs::create_dir_all(&outside).unwrap();
        fs::write(prefix.join("bin/demo"), "original command").unwrap();
        fs::write(outside.join("notes"), "keep these notes").unwrap();
        symlink(&outside, prefix.join("share")).unwrap();
        let source = dir.join("new");
        fs::write(&source, "new contents").unwrap();
        let files = [
            (Path::new("bin/demo"), Payload::File(&source)),
            (Path::new("share/notes"), Payload::File(&source)),
        ];
        assert!(install_into(None, &prefix, Managed(dir), files, owner, true, &|| false).is_err());
        assert_eq!(
            fs::read_to_string(outside.join("notes")).unwrap(),
            "keep these notes"
        );
        assert_eq!(
            fs::read_to_string(prefix.join("bin/demo")).unwrap(),
            "original command"
        );
        assert_eq!(fs::read_dir(prefix.join("bin")).unwrap().count(), 1);
    }

    #[test]
    fn maps_desktop_assets_into_xdg_directories() {
        for (input, output) in [
            ("demo.desktop", "share/applications/demo.desktop"),
            ("demo.appdata.xml", "share/metainfo/demo.appdata.xml"),
            (
                "32-apps-demo.png",
                "share/icons/hicolor/32x32/apps/demo.png",
            ),
            (
                "demo/themes/classic.desktop",
                "share/demo/themes/classic.desktop",
            ),
        ] {
            assert_eq!(data_destination(Path::new(input)), Path::new(output));
        }
    }
}
