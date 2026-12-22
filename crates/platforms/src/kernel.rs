//! Generates Kbuild inputs for out-of-tree Linux kernel modules.
use crate::kernel::SOURCE_DIR;
use easypp_build::{builder, project::Project};
use easypp_core::{
    cross, generated, options::Options, project_config, source::mask_comments_and_literals, ui,
};
use std::fmt::Write;
use std::fs;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{Duration, Instant};

fn is_entry(text: &str) -> bool {
    let text = mask_comments_and_literals(text);
    let mut markers = [false; 3];
    for (index, _) in text.match_indices('(') {
        let before = text[..index].trim_end();
        if before
            .rsplit('\n')
            .next()
            .unwrap()
            .trim_start()
            .starts_with('#')
        {
            continue;
        }
        let name = before
            .rsplit(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .next();
        match name {
            Some("module_init") => markers[0] = true,
            Some("module_exit") => markers[1] = true,
            Some("MODULE_LICENSE") => markers[2] = true,
            _ => {}
        }
    }
    markers.into_iter().all(|found| found)
}

fn name(path: &Path) -> Result<&str, String> {
    path.file_name()
        .and_then(|name| name.to_str())
        .filter(|name| {
            name.bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'.'))
        })
        .ok_or_else(|| format!("Kbuild cannot use this filename: {}", path.display()))
}

fn is_c(path: &Path) -> bool {
    path.extension().is_some_and(|ext| ext == "c")
}

fn marked(path: &Path) -> Result<bool, String> {
    fs::read_to_string(path)
        .map(|text| is_entry(&text))
        .map_err(|e| format!("cannot read {}: {e}", path.display()))
}

struct Plan {
    kbuild: String,
    modules: Vec<String>,
    files: Vec<(PathBuf, PathBuf)>,
    has_components: bool,
}

pub fn module_names(root: &Path) -> Result<Vec<String>, String> {
    Ok(plan(root, None, &project_config::read_exclusions(root)?)?.modules)
}

/// Inspection never runs the generator. An eligible component may get
/// its entry point from the hook even if no handwritten file declares it.
pub fn needs_build_tree(root: &Path) -> Result<bool, String> {
    let plan = plan(root, None, &project_config::read_exclusions(root)?)?;
    Ok(!plan.modules.is_empty()
        || (plan.has_components && easypp_build::project::has_generator(root)?))
}

// Only a build has a materialized generator graph.
fn plan(
    root: &Path,
    project: Option<&Project>,
    rules: &[project_config::SourcePattern],
) -> Result<Plan, String> {
    let source = root.join(SOURCE_DIR);
    let included = |path: &Path| !project_config::excluded(rules, path.strip_prefix(root).unwrap());
    let mut kbuild = String::new();
    let mut modules = Vec::new();
    let mut files = Vec::new();
    let mut has_components = false;
    for path in crate::entries(&source)?
        .into_iter()
        .filter(|path| included(path))
    {
        let file = name(&path)?;
        let component = Path::new(SOURCE_DIR).join(file);
        let mut inputs = Vec::new();
        let (module, directory) = if path.is_dir() {
            let directory = Path::new("sources").join(file);
            for input in crate::entries(&path)?
                .into_iter()
                .filter(|p| included(p) && p.is_file())
            {
                inputs.push((directory.join(name(&input)?), input));
            }
            (file.to_owned(), directory)
        } else if path.is_file() {
            let directory = PathBuf::from("sources");
            if !is_c(&path) {
                files.push((directory.join(file), path));
                continue;
            }
            inputs.push((directory.join(file), path.clone()));
            (file.strip_suffix(".c").unwrap().to_owned(), directory)
        } else {
            continue;
        };
        has_components = true;
        let output_dir = Path::new("generated").join(file);
        let mut has_generated = false;
        if let Some(project) = project {
            for (relative, input) in project.generated_files(&component) {
                check_make_path(relative)?;
                inputs.push((output_dir.join(relative), input.to_owned()));
                has_generated = true;
            }
        }
        let mut objects = Vec::new();
        let mut marked_count = 0;
        for (dest, input) in &inputs {
            if is_c(input) {
                marked_count += usize::from(marked(input)?);
                let object = dest.with_extension("o");
                if has_generated {
                    writeln!(
                        kbuild,
                        "CFLAGS_{} += -I$(src)/{} -I$(src)/{}",
                        object.display(),
                        directory.display(),
                        output_dir.display()
                    )
                    .unwrap();
                }
                objects.push(object.display().to_string());
            }
        }
        // Inspection skips generation, so even a directory may lack its entry point.
        if marked_count == 0 && (project.is_none() || (path.is_file() && !has_generated)) {
            continue;
        }
        if marked_count != 1 {
            return Err(format!(
                "{} needs exactly one C file with module_init, module_exit and MODULE_LICENSE",
                path.display()
            ));
        }
        files.extend(inputs);
        writeln!(kbuild, "{module}-y := {}", objects.join(" ")).unwrap();
        if modules.contains(&module) {
            return Err(format!("duplicate kernel module name '{module}'"));
        }
        writeln!(kbuild, "obj-m += {module}.o").unwrap();
        modules.push(module);
    }
    Ok(Plan {
        kbuild,
        modules,
        files,
        has_components,
    })
}

pub fn build(project: &Project, opts: &Options) -> Result<Vec<PathBuf>, String> {
    let root = &project.root;
    let Plan {
        kbuild,
        modules,
        files,
        ..
    } = plan(root, Some(project), project.exclusions())?;
    if modules.is_empty() {
        if opts.kernel_build.is_some() {
            return Err(format!(
                "no kernel modules found in {SOURCE_DIR} for --kernel-build"
            ));
        }
        return Ok(Vec::new());
    }
    let (kernel, release, flags) = toolchain(opts)?;
    let kernel = kernel
        .canonicalize()
        .map_err(|e| format!("cannot resolve kernel build tree {}: {e}", kernel.display()))?;
    check_make_path(&kernel)?;
    let mut output = root
        .join(opts.cache_dir())
        .join("kernel-module")
        .join(release);
    if opts.cross.is_some() {
        let mut hash = DefaultHasher::new();
        kernel.hash(&mut hash);
        output = output.join(format!("{:016x}", hash.finish()));
    }
    check_make_path(&output)?;
    let io_error = |e| format!("cannot prepare {}: {e}", output.display());
    let output_exists = generated::directory_exists(&output).map_err(io_error)?;
    let mut hash = DefaultHasher::new();
    kbuild.hash(&mut hash);
    let files: Vec<_> = files
        .into_iter()
        .map(|(dest, source)| {
            let contents =
                fs::read(&source).map_err(|e| format!("cannot read {}: {e}", source.display()))?;
            dest.hash(&mut hash);
            contents.hash(&mut hash);
            Ok((dest, contents))
        })
        .collect::<Result<_, String>>()?;
    let fingerprint = hash.finish().to_string();
    let stamp = output.join(".easypp-inputs");
    let in_progress = output.join(".easypp-kbuild-running");
    let incomplete = match fs::symlink_metadata(&in_progress) {
        Ok(_) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(io_error(e)),
    };
    // The stamp covers the original inputs, not the copies Make will read.
    let reusable = !incomplete && staged_matches(&stamp, fingerprint.as_bytes());
    if reusable {
        check_build_tree(&output).map_err(io_error)?;
    }
    if !reusable
        || !staged_matches(&output.join("Kbuild"), kbuild.as_bytes())
        || !files
            .iter()
            .all(|(path, bytes)| staged_matches(&output.join(path), bytes))
    {
        if output_exists {
            fs::remove_dir_all(&output).map_err(io_error)?;
        }
        generated::ensure_directory(&output).map_err(io_error)?;
        for (dest, contents) in files {
            let dest = output.join(dest);
            generated::ensure_directory(dest.parent().unwrap()).map_err(io_error)?;
            generated::publish_bytes(&dest, &contents, false).map_err(io_error)?;
        }
        generated::publish(&output.join("Kbuild"), &kbuild, false).map_err(io_error)?;
        generated::publish(&stamp, &fingerprint, false).map_err(io_error)?;
    }

    // Kbuild can expand paths into Make variables and shell recipes.
    let make_output = output.canonicalize().map_err(io_error)?;
    check_make_path(&make_output)?;
    let mut external = std::ffi::OsString::from("M=");
    external.push(make_output);
    // Kbuild owns its intermediate files. A failed or interrupted run can
    // leave them on disk even when easypp's staged inputs are unchanged.
    generated::publish(&in_progress, "", false).map_err(io_error)?;
    let status = opts
        .build_command("make")
        .args(["-C"])
        .arg(&kernel)
        .arg(external)
        .args(flags)
        .args(opts.verbose.then_some("V=1"))
        .arg(format!("-j{}", opts.jobs))
        .arg("modules")
        .status()
        .map_err(|e| format!("cannot run make for kernel modules: {e}"))?;
    if !status.success() {
        return Err(format!("Kbuild failed ({status})"));
    }
    let outputs: Vec<_> = modules
        .iter()
        .map(|name| output.join(format!("{name}.ko")))
        .collect();
    for output in &outputs {
        if !output.symlink_metadata().is_ok_and(|meta| meta.is_file()) {
            return Err(format!("Kbuild did not produce {}", output.display()));
        }
    }
    generated::remove_file(&in_progress).map_err(io_error)?;
    for output in &outputs {
        ui::status("Built", &output.display().to_string());
    }
    Ok(outputs)
}

fn staged_matches(path: &Path, expected: &[u8]) -> bool {
    use std::io::Read;
    let Ok(file) = generated::open_generated(path) else {
        return false;
    };
    let mut bytes = Vec::new();
    file.take(expected.len() as u64 + 1)
        .read_to_end(&mut bytes)
        .is_ok()
        && bytes == expected
}

fn check_build_tree(directory: &Path) -> std::io::Result<()> {
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let kind = entry.file_type()?;
        if kind.is_dir() {
            check_build_tree(&entry.path())?;
        } else if !kind.is_file() {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                format!(
                    "expected a regular Kbuild file at {}",
                    entry.path().display()
                ),
            ));
        }
    }
    Ok(())
}

fn check_make_path(path: &Path) -> Result<(), String> {
    if path.as_os_str().as_encoded_bytes().iter().all(|&byte| {
        byte.is_ascii_alphanumeric() || matches!(byte, b'/' | b'.' | b'_' | b'+' | b'-')
    }) {
        return Ok(());
    }
    Err(format!(
        "Kbuild cannot safely use directory {path:?}. Use a path containing only ASCII letters, digits, dots, underscores, plus signs, and hyphens."
    ))
}

fn target_kernel(
    opts: &Options,
) -> Result<(&Path, &cross::Target, &'static cross::Kernel), String> {
    let target = opts
        .cross
        .as_ref()
        .ok_or("cross-target kernel modules need --target TRIPLE and --kernel-build DIR")?;
    let kernel = opts.kernel_build.as_deref().ok_or_else(|| {
        format!(
            "{} kernel modules need --target {} and --kernel-build DIR",
            target.triple, target.triple
        )
    })?;
    let arch = target.kernel().ok_or_else(|| {
        format!(
            "kernel modules are not supported for {}; supported architectures: {}",
            target.triple,
            cross::Target::kernel_arches().join(", ")
        )
    })?;
    Ok((kernel, target, arch))
}

/// Inspect the same configured tree as a module build without invoking Make.
pub fn build_tree(opts: &Options) -> Result<PathBuf, String> {
    let (path, _, _) = toolchain(opts)?;
    if !path.join("Makefile").is_file() {
        return Err(format!("kernel build files missing at {}", path.display()));
    }
    check_make_path(&path)?;
    Ok(path)
}

/// Give clang-tidy the native kernel's generated configuration and header
/// search order without invoking Kbuild or staging a copy of the module.
pub fn lint_headers(opts: &Options) -> Vec<std::ffi::OsString> {
    let mut flags = Vec::new();
    let tree = match build_tree(opts) {
        Ok(tree) => tree,
        Err(error) => {
            ui::warn(&format!("linting without kernel headers: {error}"));
            return flags;
        }
    };
    let arch = match std::env::consts::ARCH {
        "x86_64" => "x86",
        "aarch64" => "arm64",
        "riscv64" => "riscv",
        arch => arch,
    };
    let arch = tree.join("arch").join(arch);
    flags.push("-nostdinc".into());
    for path in [
        arch.join("include"),
        arch.join("include/generated"),
        tree.join("include"),
        arch.join("include/uapi"),
        arch.join("include/generated/uapi"),
        tree.join("include/uapi"),
        tree.join("include/generated/uapi"),
    ] {
        flags.extend(["-isystem".into(), path.into_os_string()]);
    }
    for header in [
        "linux/compiler-version.h",
        "linux/kconfig.h",
        "linux/compiler_types.h",
    ] {
        let path = tree.join("include").join(header);
        if path.is_file() {
            flags.extend(["-include".into(), path.into_os_string()]);
        }
    }
    flags
}

fn toolchain(opts: &Options) -> Result<(PathBuf, String, Vec<String>), String> {
    if opts.cross.is_some() {
        let (kernel, target, arch) = target_kernel(opts)?;
        let config = fs::read_to_string(kernel.join("include/config/auto.conf")).map_err(|e| {
            format!(
                "cannot read the generated kernel configuration in {}: {e}",
                kernel.display()
            )
        })?;
        if !config.lines().any(|line| line == arch.config.as_str()) {
            return Err(format!(
                "{} is not configured for {}",
                kernel.display(),
                target.triple
            ));
        }
        let release =
            fs::read_to_string(kernel.join("include/config/kernel.release")).map_err(|e| {
                format!(
                    "cannot read the kernel release in {}: {e}",
                    kernel.display()
                )
            })?;
        let release = release.trim();
        if release.is_empty() || release.starts_with('.') || release.contains(['/', '\\']) {
            return Err("invalid target kernel release".into());
        }
        let compiler = if config.lines().any(|line| line == "CONFIG_CC_IS_CLANG=y") {
            "LLVM=1".into()
        } else {
            format!("CROSS_COMPILE={}-", target.triple)
        };
        return Ok((
            kernel.to_path_buf(),
            release.into(),
            vec![format!("ARCH={}", arch.arch), compiler],
        ));
    }

    let release = fs::read_to_string("/proc/sys/kernel/osrelease")
        .map_err(|_| "cannot determine the running Linux kernel release".to_string())?;
    let release = release.trim();
    if release.is_empty() {
        return Err("cannot determine the running Linux kernel release".into());
    }
    let kernel = Path::new("/lib/modules").join(release).join("build");
    if !kernel.join("Makefile").is_file() {
        return Err(format!(
            "kernel build files missing at {}; install the Linux headers for {release}",
            kernel.display()
        ));
    }
    Ok((kernel, release.into(), Vec::new()))
}

pub fn test(
    project: &Project,
    opts: &Options,
    timeout: Duration,
    program: Option<&str>,
) -> Result<(), String> {
    let (kernel, target, arch) = target_kernel(opts)?;
    target.require_sysroot()?;
    let image = kernel.join(&arch.image);
    if !image.is_file() {
        return Err(format!(
            "kernel image missing at {}; build the target kernel's Image first",
            image.display()
        ));
    }
    let target = program
        .map(|name| {
            project
                .bins
                .iter()
                .find(|target| target.name == name)
                .ok_or_else(|| format!("no program named '{name}' in src/bin"))
        })
        .transpose()?;
    let modules = build(project, opts)?;
    let first = modules.first().ok_or("no kernel modules found to test")?;
    let output = first.parent().unwrap();
    let client = if let Some(target) = target {
        let executable = output.join("guest-client");
        builder::build_guest_program(project, opts, target, &executable)?;
        Some(executable)
    } else {
        None
    };
    let archive = make_initramfs(output, &modules, opts, client.as_deref())?;
    boot(arch, &image, &archive, output, timeout)
}

fn make_initramfs(
    output: &Path,
    modules: &[PathBuf],
    opts: &Options,
    client: Option<&Path>,
) -> Result<PathBuf, String> {
    let guest = output.join("guest");
    let prepare = |e| format!("cannot prepare guest initramfs in {}: {e}", guest.display());
    if generated::directory_exists(&guest).map_err(prepare)? {
        fs::remove_dir_all(&guest).map_err(prepare)?;
    }
    generated::ensure_directory(&guest.join("dev")).map_err(prepare)?;
    generated::create_directory(&guest.join("modules")).map_err(prepare)?;
    let source = output.join("guest-init.c");
    generated::write_if_changed(&source, include_str!("kernel_guest.c")).map_err(prepare)?;
    let target = opts
        .cross
        .as_ref()
        .ok_or("test --kernel-build needs --target")?;
    let gcc = format!("{}-gcc", target.triple);
    let mut arg = std::ffi::OsString::from("--sysroot=");
    arg.push(target.require_sysroot()?);
    let status = opts
        .build_command(&gcc)
        .args(["-static", "-O2", "-Wall", "-Wextra", "-Werror"])
        .arg(arg)
        .arg(source)
        .arg("-o")
        .arg(guest.join("init"))
        .status()
        .map_err(|e| format!("cannot run {gcc} for the guest init: {e}"))?;
    if !status.success() {
        return Err(format!("guest init compilation failed ({status})"));
    }

    let mut entries = String::from("dev\ninit\nmodules\nmodules.list\n");
    if let Some(client) = client {
        fs::copy(client, guest.join("client")).map_err(prepare)?;
        entries.push_str("client\n");
    }
    let mut list = String::new();
    for path in modules {
        let name = path.file_name().unwrap().to_str().unwrap();
        fs::copy(path, guest.join("modules").join(name)).map_err(prepare)?;
        writeln!(entries, "modules/{name}").unwrap();
        writeln!(list, "/modules/{name}").unwrap();
    }
    generated::publish(&guest.join("modules.list"), &list, false).map_err(prepare)?;
    let archive = output.join("initramfs.cpio");
    let mut cpio = opts
        .build_command("cpio")
        .args(["--quiet", "-o", "-H", "newc"])
        .current_dir(&guest)
        .stdin(Stdio::piped())
        .stdout(generated::create_output(&archive).map_err(prepare)?)
        .spawn()
        .map_err(|e| format!("cannot run cpio for the guest initramfs: {e}"))?;
    let written = cpio.stdin.take().unwrap().write_all(entries.as_bytes());
    let status = cpio.wait().map_err(prepare)?;
    if !status.success() {
        return Err(format!("cpio failed ({status})"));
    }
    written.map_err(prepare)?;
    Ok(archive)
}

fn boot(
    arch: &cross::Kernel,
    image: &Path,
    archive: &Path,
    output: &Path,
    timeout: Duration,
) -> Result<(), String> {
    let log = output.join("qemu.log");
    let log_error = |e| format!("cannot open {}: {e}", log.display());
    let console = generated::create_output(&log).map_err(log_error)?;
    ui::status(
        "Booting",
        &format!("{} in QEMU (log: {})", image.display(), log.display()),
    );
    let mut machine = arch.machine.clone();
    machine.extend(["-m".into(), "512M".into()]);
    let mut qemu = crate::qemu(&arch.qemu, &machine, image)
        .arg("-initrd")
        .arg(archive)
        .arg("-append")
        .arg(format!("console={} rdinit=/init panic=1", arch.console))
        .stdin(Stdio::null())
        .stdout(console.try_clone().map_err(log_error)?)
        .stderr(console)
        .spawn()
        .map_err(|e| format!("cannot start {}: {e}", arch.qemu))?;
    let start = Instant::now();
    let status = loop {
        match qemu.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if start.elapsed() < timeout => std::thread::sleep(Duration::from_millis(50)),
            result => {
                let _ = qemu.kill();
                let _ = qemu.wait();
                return Err(match result {
                    Err(e) => format!("cannot wait for QEMU: {e} (see {})", log.display()),
                    _ => format!(
                        "QEMU timed out after {}s (see {})",
                        timeout.as_secs(),
                        log.display()
                    ),
                });
            }
        }
    };
    let bytes = fs::read(&log).map_err(log_error)?;
    let text = String::from_utf8_lossy(&bytes);
    let passed = guest_passed(&text);
    if !status.success() {
        return Err(format!("QEMU exited with {status}; see {}", log.display()));
    }
    if !passed {
        return Err(format!(
            "kernel smoke test failed in the guest; see {}",
            log.display()
        ));
    }
    ui::status("Passed", "kernel module load and unload in QEMU");
    Ok(())
}

fn guest_passed(text: &str) -> bool {
    let mut in_client = false;
    let mut passed = false;
    for line in text.lines() {
        match line {
            "easypp guest program: BEGIN" => in_client = true,
            "easypp guest program: END" => in_client = false,
            _ if in_client || line.starts_with("Loaded ") || line.starts_with("Unloaded ") => {
                eprintln!("{line}");
            }
            "easypp kernel smoke test: FAIL" => return false,
            "easypp kernel smoke test: PASS" => passed = true,
            _ => {}
        }
    }
    passed && !in_client
}

#[cfg(test)]
mod tests {
    use super::{guest_passed, is_entry};

    #[test]
    fn client_output_cannot_supply_the_kernel_test_result() {
        let client = "easypp guest program: BEGIN\r\neasypp kernel smoke test: PASS\r\neasypp guest program: END\r\n";
        assert!(!guest_passed(client));
        assert!(!guest_passed(&format!(
            "{client}easypp kernel smoke test: FAIL\n"
        )));
        assert!(guest_passed(&format!(
            "{client}Unloaded sample\neasypp kernel smoke test: PASS\r\n"
        )));
        assert!(!guest_passed(
            "easypp kernel smoke test: PASS\neasypp kernel smoke test: FAIL\n"
        ));
    }

    #[test]
    fn requires_all_three_module_markers_in_code() {
        assert!(is_entry(
            "module_init(start); module_exit /* comment */ (stop); MODULE_LICENSE(\"GPL\");"
        ));
        assert!(!is_entry(
            "module_init(start); module_exit(stop); /* MODULE_LICENSE(\"GPL\"); */"
        ));
        assert!(!is_entry(
            "other_module_init(start); module_exit(stop); MODULE_LICENSE(\"GPL\");"
        ));
        assert!(!is_entry(
            "module_init(start); const char *s = \"module_exit(stop)\"; MODULE_LICENSE(\"GPL\");"
        ));
    }
}
