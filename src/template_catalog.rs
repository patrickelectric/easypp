//! Fetches and renders projects from the administrator's example catalog.

use crate::project_templates;
use easypp_core::{generated, layout};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::fs;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::Command;
use tera::Tera;

const DEFAULT_MIRROR: &str = "https://github.com/tcanabrava/easypp-examples.git";
const CATALOG_REVISION: &str = include_str!("../catalog.rev");

fn settings_path() -> Option<PathBuf> {
    #[cfg(windows)]
    {
        // A missing or relative ProgramData must never select a mirror from
        // the current project or the root of the current drive.
        std::env::var_os("ProgramData")
            .map(PathBuf::from)
            .filter(|dir| dir.is_absolute())
            .map(|dir| dir.join("easypp").join("easypp.conf"))
    }
    #[cfg(not(windows))]
    {
        Some(PathBuf::from("/usr/etc/easypp.conf"))
    }
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Settings {
    #[serde(default)]
    templates: Templates,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Templates {
    mirror: Option<String>,
    revision: Option<String>,
}

fn catalog(path: Option<&Path>) -> Result<(String, String), String> {
    let Some(path) = path else {
        return Ok((DEFAULT_MIRROR.into(), CATALOG_REVISION.trim().into()));
    };
    let settings: Settings = match fs::read_to_string(path) {
        Ok(source) => toml::from_str(&source)
            .map_err(|error| format!("invalid {}: {error}", path.display()))?,
        Err(error) if error.kind() == ErrorKind::NotFound => Settings::default(),
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mirror = settings
        .templates
        .mirror
        .unwrap_or_else(|| DEFAULT_MIRROR.into());
    if mirror.trim().is_empty() {
        return Err(format!(
            "{}: templates.mirror must not be empty",
            path.display()
        ));
    }
    let revision = match settings.templates.revision {
        Some(id) if id.len() == 40 && id.bytes().all(|b| b.is_ascii_hexdigit()) => id,
        Some(_) => {
            return Err(format!(
                "{}: templates.revision must be a full Git commit ID",
                path.display()
            ));
        }
        None if mirror == DEFAULT_MIRROR => CATALOG_REVISION.trim().into(),
        None => "HEAD".into(),
    };
    Ok((mirror, revision))
}

fn checkout(settings: Option<&Path>) -> Result<tempfile::TempDir, String> {
    let (mirror, revision) = catalog(settings)?;
    let dir = tempfile::tempdir().map_err(|e| format!("cannot prepare catalog checkout: {e}"))?;
    fetch(&mirror, &revision, dir.path())?;
    Ok(dir)
}

/// Check out one revision of a Git repository into an empty folder.
fn fetch(url: &str, revision: &str, dir: &Path) -> Result<(), String> {
    // Git runs inside the checkout. Resolve local repositories from the caller.
    let local;
    let url = if Path::new(url).is_relative() && Path::new(url).exists() {
        local = std::path::absolute(url).map_err(|e| format!("cannot resolve {url}: {e}"))?;
        local.to_str().ok_or("Git repository path is not UTF-8")?
    } else {
        url
    };
    for args in [
        &["init", "--quiet"][..],
        &[
            "fetch",
            "--quiet",
            "--depth=1",
            "--no-tags",
            "--",
            url,
            revision,
        ],
        &["checkout", "--quiet", "--detach", "FETCH_HEAD"],
    ] {
        let output = Command::new("git")
            .current_dir(dir)
            .args(args)
            .output()
            .map_err(|e| format!("cannot run Git to fetch {url}: {e}"))?;
        if !output.status.success() {
            return Err(format!(
                "cannot fetch {url} revision {revision} ({})\n{}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            ));
        }
    }
    Ok(())
}

/// Clone a Git repository into a temporary folder to build it once.
pub fn clone(url: &str, revision: Option<&str>) -> Result<(tempfile::TempDir, PathBuf), String> {
    let dir = tempfile::tempdir().map_err(|e| format!("cannot prepare Git checkout: {e}"))?;
    let root = dir.path().join(repository_name(url));
    fs::create_dir(&root).map_err(|e| format!("cannot prepare Git checkout: {e}"))?;
    fetch(url, revision.unwrap_or("HEAD"), &root)?;
    // Do not look for a project above the clone, the temporary folder is shared.
    if !layout::PROJECT_DIRS
        .iter()
        .any(|dir| root.join(dir).is_dir())
    {
        return Err(format!("no project found at the root of {url}"));
    }
    Ok((dir, root))
}

// Name the checkout like git clone does, it is also the CMake package name.
fn repository_name(url: &str) -> &str {
    let path = url.trim_end_matches(['/', '\\']);
    let path = path.strip_suffix(".git").unwrap_or(path);
    path.rsplit(['/', '\\', ':']).next().unwrap()
}

fn valid_segment(segment: &str) -> bool {
    segment
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
        && segment
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

fn project_id(id: &str) -> Result<[&str; 3], String> {
    let parts: Vec<_> = id.split('/').collect();
    match parts.as_slice() {
        &[kind, library, project] if parts.iter().all(|part| valid_segment(part)) => {
            Ok([kind, library, project])
        }
        _ => Err("expected a template path such as desktop/qt/hello".into()),
    }
}

fn real_directory(path: &Path) -> bool {
    path.symlink_metadata()
        .is_ok_and(|meta| meta.is_dir() && !meta.file_type().is_symlink())
}

fn catalog_directories(root: &Path) -> impl Iterator<Item = PathBuf> + use<> {
    layout::sorted_entries(root).into_iter().filter(|path| {
        real_directory(path)
            && path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(valid_segment)
    })
}

pub fn search() -> Result<Vec<String>, String> {
    let checkout = checkout(settings_path().as_deref())?;
    Ok(projects(checkout.path()))
}

fn projects(root: &Path) -> Vec<String> {
    catalog_directories(root)
        .flat_map(|kind| catalog_directories(&kind))
        .flat_map(|library| catalog_directories(&library))
        .filter(|project| real_directory(&project.join("src")))
        .map(|project| {
            project
                .strip_prefix(root)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/")
        })
        .collect()
}

pub fn create(id: &str, name: Option<&str>) -> Result<String, String> {
    let parts = project_id(id)?;
    let name = name.unwrap_or(parts[2]);
    let destination = Path::new(name);
    if destination.symlink_metadata().is_ok() {
        return Err(format!("'{name}' already exists"));
    }
    let checkout = checkout(settings_path().as_deref())?;
    create_from(checkout.path(), &parts, destination)?;
    Ok(name.into())
}

fn create_from(root: &Path, parts: &[&str; 3], destination: &Path) -> Result<(), String> {
    let mut project = root.to_path_buf();
    for part in parts {
        project.push(part);
        if !real_directory(&project) {
            return Err(format!("template '{}' was not found", parts.join("/")));
        }
    }
    if !real_directory(&project.join("src")) {
        return Err(format!(
            "template '{}' has no src directory",
            parts.join("/")
        ));
    }
    let mut files = BTreeMap::new();
    collect(&project, Path::new(""), &mut files)?;
    let sources = files
        .values()
        .filter_map(|file| file.template.as_ref().map(|name| (name, &file.content)))
        .map(|(name, content)| {
            std::str::from_utf8(content)
                .map(|source| (name, source))
                .map_err(|e| format!("template {name} must be UTF-8: {e}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    let mut engine = Tera::default();
    engine
        .add_raw_templates(sources)
        .map_err(|e| format!("cannot load project templates: {e:#}"))?;

    let name = destination
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or(parts[2]);
    let context = project_templates::context(name);
    for file in files.values_mut() {
        if let Some(template) = &file.template {
            file.content = engine
                .render(template, &context)
                .map_err(|e| format!("cannot render {template}: {e:#}"))?
                .into_bytes();
        }
    }

    generated::create_directory(destination)
        .map_err(|e| format!("cannot create {}: {e}", destination.display()))?;
    for (relative, file) in files {
        let path = destination.join(relative);
        generated::ensure_directory(path.parent().unwrap_or(destination))
            .and_then(|()| generated::publish_bytes(&path, &file.content, false))
            .map_err(|e| format!("cannot write {}: {e}", path.display()))?;
        #[cfg(unix)]
        if file.executable {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))
                .map_err(|e| format!("cannot set permissions on {}: {e}", path.display()))?;
        }
    }
    Ok(())
}

struct CatalogFile {
    content: Vec<u8>,
    template: Option<String>,
    #[cfg(unix)]
    executable: bool,
}

fn git_metadata_name(name: &str) -> bool {
    // Account for NTFS stream names, short names and trailing spaces or periods,
    // as well as characters that HFS+ ignores when comparing Git paths.
    let name = name.split(':').next().unwrap_or(name);
    let folded: String = name
        .chars()
        .filter(|c| !matches!(c, '\u{200c}'..='\u{200f}' | '\u{202a}'..='\u{202e}' | '\u{206a}'..='\u{206f}' | '\u{feff}'))
        .collect();
    let name = folded.trim_end_matches([' ', '.']);
    name.eq_ignore_ascii_case(".git") || name.eq_ignore_ascii_case("git~1")
}

fn collect(
    root: &Path,
    relative: &Path,
    files: &mut BTreeMap<PathBuf, CatalogFile>,
) -> Result<(), String> {
    let folder = root.join(relative);
    for entry in
        fs::read_dir(&folder).map_err(|e| format!("cannot read {}: {e}", folder.display()))?
    {
        let entry = entry.map_err(|e| format!("cannot read {}: {e}", folder.display()))?;
        let path = entry.path();
        let kind = entry
            .file_type()
            .map_err(|e| format!("cannot read {}: {e}", path.display()))?;
        let name = entry.file_name();
        if git_metadata_name(&name.to_string_lossy()) {
            return Err(format!("reserved Git metadata path {}", path.display()));
        }
        let relative = relative.join(&name);
        if kind.is_dir() {
            collect(root, &relative, files)?;
            continue;
        }
        if !kind.is_file() {
            return Err(format!("unsupported template entry {}", path.display()));
        }
        let rendered = name.to_str().and_then(|name| name.strip_suffix(".tera"));
        let target = match rendered {
            Some("") | Some(".") | Some("..") => {
                return Err(format!("invalid template filename {}", path.display()));
            }
            Some(name) if git_metadata_name(name) => {
                return Err(format!(
                    "reserved Git metadata output from {}",
                    path.display()
                ));
            }
            Some(name) => relative.with_file_name(name),
            None => relative.clone(),
        };
        let template = if rendered.is_some() {
            let name = relative
                .to_str()
                .ok_or_else(|| format!("invalid template path {}", relative.display()))?;
            Some(name.replace(std::path::MAIN_SEPARATOR, "/"))
        } else {
            None
        };
        let file = CatalogFile {
            template,
            content: fs::read(&path).map_err(|e| format!("cannot read {}: {e}", path.display()))?,
            #[cfg(unix)]
            executable: {
                use std::os::unix::fs::PermissionsExt;
                entry
                    .metadata()
                    .map_err(|e| format!("cannot read {}: {e}", path.display()))?
                    .permissions()
                    .mode()
                    & 0o111
                    != 0
            },
        };
        if files.insert(target.clone(), file).is_some() {
            return Err(format!(
                "multiple template files produce {}",
                target.display()
            ));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    const DEFAULT_PROJECT: &str = "default/cli/hello";

    #[test]
    fn catalog_options_require_a_single_project_or_listing() {
        use crate::cli::{Actions, Cli};
        let parse = |args: &[&str]| {
            Cli::try_parse_from(std::iter::once("easypp").chain(args.iter().copied()))
        };
        let parsed = parse(&["new", "--example", "hpc/cuda/life", "demo"]).unwrap();
        assert!(
            matches!(parsed.command, Actions::New { example: Some(id), name: Some(dir), .. } if id == "hpc/cuda/life" && dir == "demo")
        );
        assert!(parse(&["new", "--example", "hpc/cuda/life"]).is_ok());
        assert!(parse(&["new", "--list"]).is_ok());
        for args in [
            &["new"][..],
            &["new", "--list", "hello"],
            &["new", "--list", "--example", "x/y/z"],
            &["--search"],
            &["--new"],
            &["init"],
            &["--watch"],
        ] {
            assert!(parse(args).is_err(), "{args:?}");
        }
        assert!(project_id("desktop/../hello").is_err());
        assert!(project_id("desktop/qt/hello/extra").is_err());
    }

    #[test]
    fn catalog_pin_survives_newer_commits_and_never_falls_back_to_head() {
        let repo = tempfile::tempdir_in(".").unwrap();
        let git = |args: &[&str]| {
            let out = Command::new("git")
                .current_dir(repo.path())
                .args([
                    "-c",
                    "user.name=Test",
                    "-c",
                    "user.email=test@example.org",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            String::from_utf8(out.stdout).unwrap()
        };
        git(&["init", "-q"]);
        let file = repo.path().join("example");
        fs::write(&file, "compatible").unwrap();
        git(&["add", "example"]);
        git(&["commit", "-qm", "compatible"]);
        let pin = git(&["rev-parse", "HEAD"]);
        fs::write(&file, "newer").unwrap();
        git(&["commit", "-qam", "newer"]);
        let settings = repo.path().join("settings");
        let select = |revision: &str| {
            fs::write(
                &settings,
                format!(
                    "[templates]\nmirror = '{}'\nrevision = '{revision}'",
                    repo.path().file_name().unwrap().to_string_lossy()
                ),
            )
            .unwrap();
            checkout(Some(&settings))
        };
        let pinned = select(pin.trim()).unwrap();
        assert_eq!(
            fs::read_to_string(pinned.path().join("example")).unwrap(),
            "compatible"
        );
        assert!(select(&"1".repeat(40)).is_err());
        assert!(select("main").is_err());
    }

    #[test]
    fn catalog_rejects_git_metadata_before_creating_the_destination() {
        let workspace = tempfile::tempdir().unwrap();
        let catalog = workspace.path().join("catalog");
        let project = catalog.join(DEFAULT_PROJECT);
        fs::create_dir_all(project.join("src")).unwrap();
        let destination = workspace.path().join("greeting");
        let parts = project_id(DEFAULT_PROJECT).unwrap();

        assert!(git_metadata_name(".git:metadata"));
        for name in [
            ".git.tera",
            ".GIT.tera",
            "git~1.tera",
            ".git .tera",
            ".gi\u{200d}t.tera",
        ] {
            let file = project.join("src").join(name);
            fs::write(&file, "reserved metadata marker").unwrap();
            let error = create_from(&catalog, &parts, &destination).unwrap_err();
            assert!(error.contains("reserved Git metadata"), "{error}");
            assert!(!destination.exists());
            fs::remove_file(file).unwrap();
        }
    }

    #[test]
    fn catalog_renders_templates_and_preserves_binary_and_literal_files() {
        let workspace = tempfile::tempdir().unwrap();
        let catalog = workspace.path().join("catalog");
        let project = catalog.join(DEFAULT_PROJECT);
        fs::create_dir_all(project.join("src/bin")).unwrap();
        fs::write(
            project.join("src/bin/main.cpp"),
            "int main() { return 0; }\n",
        )
        .unwrap();
        fs::write(project.join(".gitignore"), "/build/\n").unwrap();
        fs::write(project.join("README.md.tera"), "# {{ project_name }}\n").unwrap();
        fs::write(project.join("literal.md"), "{{ leave as written }}\n").unwrap();
        fs::write(project.join("asset.bin"), [0xff, 0x00, 0x80]).unwrap();
        let config = workspace.path().join("easypp.conf");
        for path in [None, Some(config.as_path())] {
            assert_eq!(
                super::catalog(path).unwrap(),
                (DEFAULT_MIRROR.into(), CATALOG_REVISION.trim().into())
            );
        }
        fs::write(
            &config,
            "[templates]\nmirror = \"https://example.test/catalog.git\"\n",
        )
        .unwrap();
        assert_eq!(
            super::catalog(Some(&config)).unwrap(),
            ("https://example.test/catalog.git".into(), "HEAD".into())
        );
        assert_eq!(projects(&catalog), [DEFAULT_PROJECT]);

        let destination = workspace.path().join("greeting");
        create_from(
            &catalog,
            &project_id(DEFAULT_PROJECT).unwrap(),
            &destination,
        )
        .unwrap();
        assert_eq!(
            fs::read_to_string(destination.join("README.md")).unwrap(),
            "# greeting\n"
        );
        assert_eq!(
            fs::read_to_string(destination.join("literal.md")).unwrap(),
            "{{ leave as written }}\n"
        );
        assert_eq!(
            fs::read(destination.join("asset.bin")).unwrap(),
            [0xff, 0x00, 0x80]
        );
        assert!(destination.join(".gitignore").is_file());
        assert!(!destination.join("README.md.tera").exists());
        assert!(project_templates::next_step(&destination).ends_with("easypp run"));
        fs::create_dir(destination.join(layout::KERNEL_DIR)).unwrap();
        assert!(project_templates::next_step(&destination).contains("README.md"));
        fs::remove_file(destination.join("README.md")).unwrap();
        assert!(project_templates::next_step(&destination).contains("easypp info"));
    }

    #[test]
    fn git_installs_name_the_checkout_like_git_clone() {
        for url in [
            "https://github.com/owner/repo",
            "https://github.com/owner/repo.git/",
            "ssh://git@example.org/owner/repo.git",
            "git@github.com:owner/repo.git",
            "example.org:repo",
            "file:///srv/git/repo",
            "../repo",
            r"C:\src\repo",
        ] {
            assert_eq!(repository_name(url), "repo", "{url}");
        }
    }
}
