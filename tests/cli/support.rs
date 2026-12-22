pub(super) use std::fs;
pub(super) use std::path::{Path, PathBuf};
pub(super) use std::process::{Command, Output};

pub(super) struct Project {
    pub(super) dir: PathBuf,
}

pub(super) fn read_json(path: impl AsRef<Path>) -> serde_json::Value {
    let path = path.as_ref();
    let data = fs::read(path).unwrap_or_else(|e| panic!("{}: {e}", path.display()));
    serde_json::from_slice(&data).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

pub(super) fn example_path(path: &str) -> PathBuf {
    std::env::var_os("EASYPP_EXAMPLES_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|| Path::new(env!("CARGO_MANIFEST_DIR")).join("../easypp-examples"))
        .join(path)
}

impl Project {
    pub(super) fn temporary(test: &str) -> Project {
        let parent = tempfile::Builder::new()
            .prefix(&format!("easypp-it-{test}-"))
            .tempdir()
            .unwrap()
            .keep();
        Project {
            dir: parent.join("p"),
        }
    }

    /// `easypp new` in a fresh temporary folder.
    pub(super) fn new(test: &str) -> Project {
        let project = Self::temporary(test);
        let out = Command::new(easypp())
            .arg("new")
            .arg("p")
            .current_dir(project.dir.parent().unwrap())
            .output()
            .unwrap();
        assert!(out.status.success(), "easypp new failed: {}", text(&out));
        project
    }

    pub(super) fn copy_example(example: &Path) -> Project {
        let project = Self::temporary(&example.file_name().unwrap().to_string_lossy());
        fs::create_dir(&project.dir).unwrap();
        let mut copy = Command::new("cp");
        copy.arg("-a");
        let entries = fs::read_dir(example).unwrap_or_else(|error| {
            panic!("cannot read example {}: {error}. Check the example catalog checkout or EASYPP_EXAMPLES_DIR", example.display())
        });
        for entry in entries {
            let entry = entry.unwrap();
            if !matches!(
                entry.file_name().to_str(),
                Some("build" | "compile_commands.json" | "build-cmake")
            ) {
                copy.arg(entry.path());
            }
        }
        let out = copy.arg(&project.dir).output().unwrap();
        assert!(
            out.status.success(),
            "copy {}: {}",
            example.display(),
            text(&out)
        );
        project
    }

    pub(super) fn write(&self, path: &str, content: &str) -> &Self {
        let path = self.dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
        self
    }

    pub(super) fn remove(&self, path: &str) {
        let path = self.dir.join(path);
        if path.is_dir() {
            fs::remove_dir_all(path).unwrap();
        } else {
            fs::remove_file(path).unwrap();
        }
    }

    pub(super) fn run(&self, args: &[&str]) -> Output {
        Command::new(easypp())
            .args(args)
            .current_dir(&self.dir)
            .output()
            .unwrap()
    }

    /// Host discovery is shared only for a toolchain without project-specific flags.
    pub(super) fn cached_toolchain(&self) -> Command {
        let mut command = Command::new(easypp());
        for name in [
            "CPPFLAGS",
            "CFLAGS",
            "CXXFLAGS",
            "LDFLAGS",
            "CPATH",
            "C_INCLUDE_PATH",
            "CPLUS_INCLUDE_PATH",
            "LIBRARY_PATH",
            "PKG_CONFIG_PATH",
            "COMPILER_PATH",
            "SDKROOT",
            "GCC_EXEC_PREFIX",
        ] {
            command.env_remove(name);
        }
        command
            .env("XDG_CACHE_HOME", self.dir.join("cache"))
            .env("CC", self.dir.join("clang"))
            .env("CXX", "clang++")
            .env("PKG_CONFIG_LIBDIR", self.dir.join("pc"));
        command
    }

    pub(super) fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "easypp {args:?} failed:\n{}",
            text(&out)
        );
        text(&out)
    }

    pub(super) fn fails(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            !out.status.success(),
            "easypp {args:?} should have failed:\n{}",
            text(&out)
        );
        text(&out)
    }

    pub(super) fn exists(&self, path: &str) -> bool {
        self.dir.join(path).exists()
    }
}

pub(super) struct Watch {
    child: std::process::Child,
    log: PathBuf,
}

impl Watch {
    pub(super) fn start(p: &Project, mut command: Command) -> Self {
        let log = p.dir.join("watch.log");
        if command.get_current_dir().is_none() {
            command.current_dir(&p.dir);
        }
        let child = command
            .args(["watch", "--release"])
            .stderr(fs::File::create(&log).unwrap())
            .spawn()
            .unwrap();
        Self { child, log }
    }

    pub(super) fn until(&mut self, condition: impl Fn(&str) -> bool) {
        use std::time::{Duration, Instant};
        let deadline = Instant::now() + Duration::from_secs(8);
        loop {
            let log = fs::read_to_string(&self.log).unwrap();
            if condition(&log) {
                return;
            }
            assert!(
                Instant::now() < deadline && self.child.try_wait().unwrap().is_none(),
                "{log}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
}

impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.child.kill();
        self.child.wait().unwrap();
    }
}

impl Drop for Project {
    fn drop(&mut self) {
        // Snapshot subdirectories are read-only. Never traverse task symlinks.
        fn writable(dir: &Path) {
            use std::os::unix::fs::PermissionsExt;
            if dir.symlink_metadata().is_ok_and(|m| m.is_dir()) {
                let _ = fs::set_permissions(dir, fs::Permissions::from_mode(0o700));
                for entry in fs::read_dir(dir).into_iter().flatten().flatten() {
                    writable(&entry.path());
                }
            }
        }
        let parent = self.dir.parent().unwrap();
        // A test may have moved a sealed snapshot outside the history.
        if let Err(e) = fs::remove_dir_all(parent)
            && e.kind() == std::io::ErrorKind::PermissionDenied
        {
            writable(parent);
            let _ = fs::remove_dir_all(parent);
        }
    }
}

pub(super) fn easypp() -> &'static str {
    env!("CARGO_BIN_EXE_easypp")
}

pub(super) fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

pub(super) fn git_in(repo: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .current_dir(repo)
        .args([
            "-c",
            "user.name=Test",
            "-c",
            "user.email=test@example.invalid",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", text(&out));
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

pub(super) fn have(tool: &str) -> bool {
    Command::new(tool)
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success())
}

/// Find the real tool, skipping compiler cache masquerade symlinks.
pub(super) fn real_tool(name: &str) -> PathBuf {
    easypp_core::process::compiler_in_path(name).unwrap_or_else(|| panic!("{name} is required"))
}
