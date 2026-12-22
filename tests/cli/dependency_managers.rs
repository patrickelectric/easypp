use super::support::*;

fn command(project: &Project, args: &[&str]) -> Command {
    let path = std::env::join_paths(
        std::iter::once(project.dir.join("tools"))
            .chain(std::env::split_paths(&std::env::var_os("PATH").unwrap())),
    )
    .unwrap();
    let mut command = Command::new(easypp());
    command
        .args(args)
        .current_dir(&project.dir)
        .env("PATH", path)
        .env("VCPKG_DEFAULT_TRIPLET", "fixture-linux");
    command
}

fn invoke(project: &Project, args: &[&str]) -> Output {
    command(project, args).output().unwrap()
}

fn fixture(project: &Project, name: &str, body: &str) {
    use std::os::unix::fs::PermissionsExt;
    let script = format!("tools/{name}");
    project
        .write(
            "src/bin/check.c",
            "#include <easypp_manager_probe.h>\nint main(void) { return probe() != 42; }\n",
        )
        .write("probe.h", "int probe(void);\n")
        .write("probe.c", "int probe(void) { return 42; }\n")
        .write(
            "tools/make-package",
            r#"#!/bin/sh
set -eu
prefix=$1
lib=$2
mkdir -p "$prefix/include" "$lib/pkgconfig"
cp probe.h "$prefix/include/easypp_manager_probe.h"
clang -c probe.c -o "$lib/probe.o"
ar rcs "$lib/libeasypp-manager-probe.a" "$lib/probe.o"
printf '%s\n' "includedir=$prefix/include" "libdir=$lib" 'Name: easypp-manager-probe' \
    'Description: Test dependency' 'Version: 1' 'Cflags: -I"${includedir}"' \
    'Libs: -L"${libdir}" -leasypp-manager-probe' >"$lib/pkgconfig/easypp-manager-probe.pc"
"#,
        )
        .write(&script, body);
    for command in [script.as_str(), "tools/make-package"] {
        fs::set_permissions(project.dir.join(command), fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn assert_ok(project: &Project, args: &[&str]) -> String {
    let result = invoke(project, args);
    assert!(
        result.status.success(),
        "easypp {args:?}: {}",
        text(&result)
    );
    text(&result)
}

fn assert_stale(project: &Project, manager: &str) {
    let result = invoke(project, &["build", "--no-provision", "--release"]);
    assert!(!result.status.success(), "{}", text(&result));
    let diagnostics = text(&result);
    assert!(
        diagnostics.contains("Provisioning is disabled by --no-provision"),
        "{diagnostics}"
    );
    assert!(diagnostics.contains(manager), "{diagnostics}");
}

#[test]
fn interrupted_installers_keep_the_project_locked_until_they_exit() {
    use std::fs::TryLockError;
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;

    for (manager, manifest) in [("vcpkg", "vcpkg.json"), ("spack", "spack.yaml")] {
        let project = Project::temporary("interrupted-installer");
        project.write(manifest, "{}\n");
        fixture(&project, manager, "#!/bin/sh\necho started\nread -r line\n");
        let mut install = command(&project, &["deps", "install"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        // Keep the installer's stdin open through the death of its parent.
        let release = install.stdin.take().unwrap();
        let mut output = BufReader::new(install.stdout.take().unwrap());
        let mut started = String::new();
        output.read_line(&mut started).unwrap();
        assert_eq!(started.trim(), "started");
        install.kill().unwrap();
        install.wait().unwrap();
        let lock = fs::File::open(&project.dir).unwrap();
        let acquired = lock.try_lock();
        drop(release);
        assert!(
            matches!(acquired, Err(TryLockError::WouldBlock)),
            "{manager}"
        );
        assert_stale(&project, if manager == "spack" { "Spack" } else { manager });
        assert_ok(&project, &["clean"]);
    }
}

#[test]
fn watch_refreshes_package_selection_and_installed_flags() {
    let p = Project::temporary("watch-manager");
    fixture(
        &p,
        "vcpkg",
        r#"#!/bin/sh
set -eu
prefix="$PWD/build/vcpkg/fixture-linux"
tools/make-package "$prefix" "$prefix/lib"
"#,
    );
    let mut watch = Watch::start(&p, command(&p, &[]));
    watch.until(|_| p.exists("compile_commands.json"));
    p.write("vcpkg.json", "{}\n");
    watch.until(|log| log.contains("vcpkg metadata is missing"));
    assert!(!p.exists("build/vcpkg"));
    assert_ok(&p, &["deps", "install", "--release"]);
    let flags = |text: &str| {
        fs::read_to_string(p.dir.join("compile_commands.json")).is_ok_and(|db| db.contains(text))
    };
    watch.until(|_| flags("/fixture-linux/include"));

    let pc = "build/vcpkg/fixture-linux/lib/pkgconfig/easypp-manager-probe.pc";
    let metadata = fs::read_to_string(p.dir.join(pc)).unwrap();
    p.write(pc, &metadata.replace("Cflags:", "Cflags: -DREFRESHED"));
    watch.until(|_| flags("-DREFRESHED"));
    p.write("easypp.conf", "dependency_manager = 'spack'\n");
    watch.until(|log| log.contains("Spack metadata is missing"));
    p.write("easypp.conf", "dependency_manager = 'none'\n");
    watch.until(|_| flags("check.c") && !flags("/fixture-linux/include"));
}

#[test]
fn watch_recovers_from_ambiguous_manifests_at_startup() {
    let p = Project::temporary("watch-manifests");
    p.write("src/bin/check.c", "int main(void) { return 0; }\n")
        .write("spack.yaml", "{}\n")
        .write("conanfile.txt", "[requires]\n");
    let mut watch = Watch::start(&p, command(&p, &[]));
    watch.until(|log| log.contains("multiple dependency manifests"));
    p.write("easypp.conf", "dependency_manager = 'none'\n");
    watch.until(|_| p.exists("compile_commands.json"));
}

#[test]
fn pinned_modules_prepare_packages_before_lmod_searches_for_headers() {
    let p = Project::temporary("managed-hpc-headers");
    fixture(
        &p,
        "vcpkg",
        r#"#!/bin/sh
set -eu
test "$LOADEDMODULES" = compiler/1
prefix=${3#--x-install-root=}/fixture-linux
cd "$PROJECT"
tools/make-package "$prefix" "$prefix/lib"
"#,
    );
    fixture(
        &p,
        "lmod",
        r#"#!/bin/sh
if [ "$2 $3" = "load compiler/1" ]; then
    echo 'export LOADEDMODULES=compiler/1'
else
    echo "unexpected Lmod search: $*" >&2
    exit 1
fi
"#,
    );
    p.write("easypp.conf", "[environment.lab.lmod]\nmodules = ['compiler/1']\n[environment.lab.packages]\nvcpkg = ['probe']\n");
    let run = |extra: &[&str]| {
        command(&p, &["run", "--release", "--environment", "lab"])
            .args(extra)
            .env("PROJECT", &p.dir)
            .env("LMOD_CMD", p.dir.join("tools/lmod"))
            .env_remove("LOADEDMODULES")
            .env("EASYBUILD_PREFIX", p.dir.join("prefix"))
            .output()
            .unwrap()
    };
    let missing = run(&["--no-provision"]);
    assert!(
        text(&missing).contains("deps install --environment lab"),
        "{}",
        text(&missing)
    );
    for args in [&[][..], &["--no-provision"]] {
        let out = run(args);
        assert!(out.status.success(), "{}", text(&out));
    }
    assert!(!p.exists("easypp.lock"));
}

#[test]
fn vcpkg_switches_between_inherited_and_inline_packages_offline() {
    let p = Project::temporary("vcpkg-switch");
    fixture(&p, "vcpkg", "#!/bin/sh\ntest -f vcpkg.json\n");
    p.write("src/bin/check.c", "int main(void) { return 0; }\n")
        .write("vcpkg.json", r#"{"dependencies":["fmt"]}"#);
    let inherited = "[environment.lab]\n";
    let inline = "[environment.lab.packages]\nvcpkg = ['zlib']\n";
    for config in [inherited, inline] {
        p.write("easypp.conf", config);
        assert_ok(&p, &["deps", "install", "--environment", "lab"]);
    }
    p.remove("tools/vcpkg");
    for config in [inherited, inline] {
        p.write("easypp.conf", config);
        assert_ok(&p, &["build", "--no-provision", "--environment", "lab"]);
    }
}

#[test]
fn vcpkg_manifest_drives_both_profiles_and_refreshes_when_inputs_change() {
    let project = Project::temporary("vcpkg-manager");
    project.write(
        "vcpkg.json",
        "{\"dependencies\":[\"easypp-manager-probe\"]}\n",
    );
    fixture(
        &project,
        "vcpkg",
        r#"#!/bin/sh
set -eu
[ "$1" = install ]
[ "$2" = --triplet=fixture-linux ]
root=${3#--x-install-root=}
[ "$root" = "$PWD/build/vcpkg" ]
prefix="$root/fixture-linux"
mkdir -p "$root/vcpkg"
: >"$root/vcpkg/status"
tools/make-package "$prefix" "$prefix/lib"
tools/make-package "$prefix" "$prefix/debug/lib"
printf 'install\n' >>vcpkg-calls
if [ -f change-input ]; then printf '{ "overlay-ports": [] }\n' >vcpkg-configuration.json; fi
"#,
    );
    assert_stale(&project, "vcpkg");
    assert!(!project.exists("vcpkg-calls"));
    assert_ok(&project, &["deps", "install", "--release"]);
    assert_ok(&project, &["run", "--release", "--no-provision"]);
    assert_ok(&project, &["run", "--no-provision"]);
    let database = fs::read_to_string(project.dir.join("compile_commands.json")).unwrap();
    assert!(database.contains("/fixture-linux/include"), "{database}");
    assert!(assert_ok(&project, &["info", "--release"]).contains("easypp-manager-probe (vcpkg)"));
    assert_eq!(
        fs::read_to_string(project.dir.join("vcpkg-calls")).unwrap(),
        "install\n"
    );

    project.write("vcpkg-configuration.json", "{}\n");
    assert_stale(&project, "vcpkg");
    assert_ok(&project, &["build", "--release"]);
    assert_eq!(
        fs::read_to_string(project.dir.join("vcpkg-calls")).unwrap(),
        "install\ninstall\n"
    );
    project.remove("build/vcpkg/fixture-linux/lib/pkgconfig/easypp-manager-probe.pc");
    assert_stale(&project, "vcpkg");
    project.write("change-input", "");
    let result = invoke(&project, &["deps", "install", "--release"]);
    assert!(!result.status.success(), "{}", text(&result));
    assert!(text(&result).contains("inputs changed during installation"));
    assert_stale(&project, "vcpkg");
    project.remove("change-input");
    assert_ok(&project, &["run", "--release"]);
}

#[test]
fn spack_manifest_drives_installation_and_lockfile_changes() {
    let project = Project::temporary("spack-manager");
    project.write(
        "spack.yaml",
        "spack:\n  specs: [easypp-manager-probe]\n  view: true\n",
    );
    fixture(
        &project,
        "spack",
        r#"#!/bin/sh
set -eu
[ "$1" = -e ] && [ "$2" = . ] && [ "$3" = install ] && [ "$4" = -j ]
view="$PWD/.spack-env/view"
tools/make-package "$view" "$view/lib64"
printf '{}\n' >spack.lock
printf 'install\n' >>spack-calls
"#,
    );
    assert_stale(&project, "Spack");
    let invalid = project.fails(&["deps", "add", "fmt/11.0.2"]);
    assert!(invalid.contains("conanfile.txt"), "{invalid}");
    assert!(!project.exists("conanfile.txt"));
    assert!(!project.exists("spack-calls"));
    assert_ok(&project, &["run", "--release"]);
    assert_ok(&project, &["build", "--no-provision"]);
    assert!(assert_ok(&project, &["info", "--release"]).contains("easypp-manager-probe (Spack)"));

    project.write("spack.lock", "{\"changed\":true}\n");
    assert_stale(&project, "Spack");
    assert_ok(&project, &["deps", "install"]);
    assert_eq!(
        fs::read_to_string(project.dir.join("spack-calls")).unwrap(),
        "install\ninstall\n"
    );
}

#[test]
fn ambiguous_manifests_require_an_explicit_manager() {
    let project = Project::new("manager-selection");
    project
        .write("conanfile.txt", "[requires]\n")
        .write("vcpkg.json", "{\"dependencies\":[]}\n");
    assert!(
        project
            .fails(&["build", "--no-provision"])
            .contains("multiple dependency manifests")
    );
    project.write("build/stale", "old build");
    if have("clang-format") {
        project.ok(&["fmt", "--check"]);
    }
    let clean = command(&project, &["clean"])
        .current_dir(project.dir.join("src/bin"))
        .env("CFLAGS", "'")
        .output()
        .unwrap();
    assert!(clean.status.success(), "{}", text(&clean));
    assert!(!project.exists("build/stale"));
    project.write("easypp.conf", "dependency_manager = \"vcpkg\"\n");
    assert_stale(&project, "vcpkg");
    project.write("easypp.conf", "dependency_manager = \"none\"\n");
    assert_ok(&project, &["run", "--release", "--no-provision"]);
}

#[test]
fn empty_manifests_do_not_require_package_metadata_outputs() {
    use std::os::unix::fs::PermissionsExt;

    for (manager, manifest, input, script) in [
        (
            "vcpkg",
            "vcpkg.json",
            "{\"dependencies\":[]}\n",
            "#!/bin/sh\n[ \"$1\" = install ]\n",
        ),
        (
            "spack",
            "spack.yaml",
            "spack:\n  specs: []\n",
            "#!/bin/sh\nif [ \"$3\" = find ]; then printf '[]'; fi\n",
        ),
    ] {
        let project = Project::new(manager);
        let tool = format!("tools/{manager}");
        project.write(manifest, input).write(&tool, script);
        fs::set_permissions(project.dir.join(tool), fs::Permissions::from_mode(0o755)).unwrap();
        assert_ok(&project, &["run", "--release"]);
        assert_ok(&project, &["run", "--release", "--no-provision"]);
    }
}

#[test]
fn equivalent_source_selections_keep_the_cached_commit_when_a_tag_moves() {
    let p = Project::temporary("source-selection");
    p.write(
        "src/bin/check.c",
        "#include <value.h>\nint main(void){return VALUE!=11;}\n",
    )
    .write("../repo/include/value.h", "#define VALUE 11\n")
    .write("../repo/LICENSE", "test fixture");
    let git = |args: &[&str]| git_in(&p.dir.join("../repo"), args);
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "original"]);
    git(&["tag", "stable"]);
    let pin = git(&["rev-parse", "HEAD"]);
    let manifest = |reference: &str, files: &str| {
        p.write(
            "easypp.conf",
            &format!("[dependencies]\nlib={{git='../repo',{reference},files=[{files}]}}\n"),
        );
    };
    manifest("tag='stable'", "'include','LICENSE'");
    p.ok(&["build", "--release", "--report"]);
    p.write("../repo/include/value.h", "#define VALUE 42\n");
    git(&["commit", "-qam", "different"]);
    git(&["tag", "-f", "stable"]);
    manifest("tag='stable'", "'LICENSE','include','include'");
    assert!(!p.ok(&["deps", "install"]).contains("Fetching"));
    p.ok(&["run", "--release", "--no-provision"]);
    let report = "build/release/build-report.json";
    p.ok(&["build", "--release", "--frozen", report]);

    // Changing the actual pin must still verify the tag against the repository.
    manifest(&format!("tag='stable',rev='{pin}'"), "'LICENSE','include'");
    assert!(p.fails(&["deps", "install"]).contains("expected commit"));
    manifest(&format!("rev='{pin}'"), "'LICENSE','include'");
    p.ok(&["deps", "install"]);
    p.remove("../repo");
    p.ok(&["build", "--release", "--report", "--no-provision"]);
    let mut previous = read_json(p.dir.join(report));
    let spec = &mut previous["source_dependencies"]["lib"]["source"];
    spec["files"] = serde_json::json!(["include", "LICENSE"]);
    spec["rev"] = pin.to_uppercase().into();
    p.write(report, &previous.to_string());
    manifest(
        &format!("rev='{}'", pin.to_uppercase()),
        "'include','LICENSE'",
    );
    p.ok(&["build", "--release", "--frozen", report]);
    p.ok(&["run", "--release", "--no-provision"]);
    manifest(&format!("rev='{pin}'"), "'include'");
    assert!(
        p.fails(&["build", "--no-provision"])
            .contains("out of date")
    );
}

#[test]
fn git_sources_pin_tags_reuse_offline_and_preserve_good_copies_on_failure() {
    let p = Project::temporary("source-git");
    p.write(
        "src/bin/check.c",
        "#include <answer.h>\nint main(void){return answer()!=42;}\n",
    )
    .write("../git repo/include/answer.h", "int answer(void);\n")
    .write("../git repo/src/answer.c", "int answer(void){return 42;}\n")
    .write("../git repo/tests/fail.c", "#error skip tests\n");
    let repo = p.dir.join("../git repo");
    let git = |args: &[&str]| git_in(&repo, args);
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "good"]);
    git(&["tag", "-a", "v1.0", "-m", "stable"]);
    let pin = git(&["rev-parse", "HEAD"]);
    p.write("../git repo/src/answer.c", "#error wrong revision\n");
    git(&["commit", "-qam", "newer"]);
    let manifest = |fields: &str| {
        p.write(
            "easypp.conf",
            &format!("[dependencies]\nanswer = {{ git = '../git repo', {fields} }}\n"),
        );
    };
    manifest("tag = 'v1.0'");
    assert!(
        p.fails(&["build", "--no-provision"])
            .contains("deps install")
    );
    assert!(!p.exists("src/thirdparty"));
    p.ok(&["build", "--release", "--report"]);
    let report = "build/release/build-report.json";
    let result = read_json(p.dir.join(report));
    assert_eq!(result["source_dependencies"]["answer"]["commit"], pin);
    let managed = "src/thirdparty/.easypp/answer";
    assert!(!p.exists(&format!("{managed}/.git")));
    assert!(!p.exists(&format!("{managed}/tests")));
    manifest("tag = 'v1.0', rev = '0000000000000000000000000000000000000000'");
    assert!(p.fails(&["deps", "install"]).contains("expected commit"));
    manifest("tag = 'v1.0'");
    p.ok(&["build", "--release", "--frozen", report]);
    manifest(&format!("rev = '{pin}'"));
    assert!(
        p.fails(&["build", "--release", "--frozen", report])
            .contains("out of date")
    );
    p.ok(&["deps", "install"]);
    fs::rename(&repo, p.dir.join("../unavailable")).unwrap();
    p.ok(&["run", "--release", "--no-provision"]);
    p.ok(&["build", "--release"]);
    assert!(
        p.fails(&["build", "--release", "--frozen", report])
            .contains("source_dependencies")
    );
    let marker = format!("{managed}/.easypp-source.json");
    let original = fs::read_to_string(p.dir.join(&marker)).unwrap();
    let mut record: serde_json::Value = serde_json::from_str(&original).unwrap();
    record["commit"] = "1111111111111111111111111111111111111111".into();
    p.write(&marker, &record.to_string());
    assert!(p.fails(&["deps", "install"]).contains("expected commit"));
    assert!(
        p.fails(&["build", "--release", "--report", "--no-provision"])
            .contains("expected commit")
    );
    record["commit"] = serde_json::Value::Null;
    p.write(&marker, &record.to_string());
    assert!(p.fails(&["build", "--release"]).contains("invalid commit"));
    p.write(&marker, &original);
    p.write(&format!("{managed}/include/answer.h"), "locally modified");
    assert!(p.fails(&["build"]).contains("modified dependency"));
}

#[test]
fn watch_keeps_the_last_database_until_source_dependencies_match() {
    let p = Project::temporary("watch-source");
    p.write(
        "src/bin/check.c",
        "#include <value.h>\nint main(void) { return value(); }\n",
    )
    .write("easypp.conf", "[dependencies]\nlib = {path='../first'}\n");
    for (name, value) in [("first", 11), ("second", 22)] {
        p.write(&format!("../{name}/include/value.h"), "int value(void);\n")
            .write(
                &format!("../{name}/src/value.c"),
                "int value(void) { return VALUE; }\n",
            )
            .write(
                &format!("../{name}/easypp.conf"),
                &format!("[[compile]]\npath='src'\nflags=['-DVALUE={value}']\n"),
            );
    }
    p.ok(&["deps", "install"]);
    let mut watch = Watch::start(&p, Command::new(easypp()));
    let database = || fs::read_to_string(p.dir.join("compile_commands.json")).unwrap_or_default();
    watch.until(|_| database().contains("-DVALUE=11"));
    let original = database();
    p.write(
        "easypp.conf",
        "[[compile]]\npath='src/bin'\nflags=['-DNEW']\n[dependencies]\nlib = {path='../second'}\n",
    );
    watch.until(|log| log.contains("source dependency missing or out of date"));
    assert_eq!(database(), original);
    p.ok(&["deps", "install"]);
    watch.until(|_| database().contains("-DVALUE=22"));
    assert!(database().contains("-DNEW"));
    assert!(!database().contains("-DVALUE=11"));
}

#[test]
fn local_sources_override_git_refresh_and_stop_participating_when_removed() {
    let p = Project::temporary("source-local");
    p.write("src/bin/check.c","#include <stdio.h>\n#include <value.h>\nint main(void){printf(\"value=%d\\n\",VALUE);}\n")
        .write("../work/include/value.h","#define VALUE 11\n")
        .write("../work/src/bad.c","#error excluded\n")
        .write("easypp.conf","[dependencies]\nexample = {git='../missing', tag='v1', path='../work', files=['include']}\n");
    assert!(p.ok(&["run", "--release"]).contains("value=11"));
    p.write("../work/include/value.h", "#define VALUE 22\n");
    assert!(
        p.fails(&["build", "--no-provision"])
            .contains("out of date")
    );
    assert!(p.ok(&["run", "--release"]).contains("value=22"));
    p.write("easypp.conf", "");
    assert!(p.fails(&["build", "--release"]).contains("value.h"));
    p.write(
        "easypp.conf",
        "[dependencies]\nexample = {path='../work', files=['include']}\n",
    );
    p.ok(&["deps", "install"]);
    p.ok(&["run", "--release", "--no-provision"]);
}

#[test]
fn source_inputs_reject_unsafe_names_refs_and_symlinks() {
    use std::os::unix::fs::symlink;
    let p = Project::temporary("source-boundary");
    p.write("src/bin/main.c", "int main(void){}\n");
    for entry in [
        "'../escape' = {path='..'}",
        "lib = {git='ext::tool',tag='v1'}",
        "lib = {git='../repo',tag='foo:bar'}",
        "lib = {git='../repo',rev='main'}",
        "lib = {git='../repo'}",
        "lib = {path='../repo',files=['../escape']}",
    ] {
        p.write("easypp.conf", &format!("[dependencies]\n{entry}"));
        assert!(p.fails(&["deps", "install"]).contains("easypp.conf"));
    }
    p.write("easypp.conf", "[dependencies]\nlib = {path='../repo'}")
        .write("../repo/include/input.h", "ok");
    symlink("input.h", p.dir.join("../repo/include/link.h")).unwrap();
    assert!(p.fails(&["build"]).contains("unsupported dependency entry"));
    assert!(!p.exists("src/thirdparty/.easypp/lib"));
    p.remove("../repo/include/link.h");
    p.remove("src/thirdparty/.easypp");
    symlink(p.dir.join("../repo"), p.dir.join("src/thirdparty/.easypp")).unwrap();
    p.fails(&["deps", "install"]);
    assert!(!p.exists("../repo/lib"));
}

#[test]
fn nested_git_sources_compile_with_scoped_flags_and_rebuild_offline() {
    let p = Project::temporary("nested-git");
    p.write("src/bin/check.c", "#include <outer.h>\nint main(void){return outer()!=42;}\n")
        .write("easypp.conf", "[dependencies]\nouter={git='../outer',tag='v1',files=['include','src']}\n")
        .write("../outer/easypp.conf", "[dependencies]\ninner={git='../inner',tag='v1'}\n")
        .write("../outer/include/outer.h","int outer(void);\n")
        .write("../outer/src/outer.c", "#include <inner.h>\n#ifdef VALUE\n#error flag leaked\n#endif\nint outer(void){return inner();}\n")
        .write("../inner/easypp.conf", "version='1.0'\n[[compile]]\npath='src'\nflags=['-DVALUE=42']\n")
        .write("../inner/include/inner.h", "int inner(void);\n")
        .write("../inner/src/inner.c", "int inner(void){return VALUE;}\n");
    for dir in ["../inner", "../outer"] {
        let git = |args: &[&str]| git_in(&p.dir.join(dir), args);
        git(&["init", "-q"]);
        git(&["add", "."]);
        git(&["commit", "-qm", "initial"]);
        git(&["tag", "v1"]);
    }
    let pin = git_in(&p.dir.join("../inner"), &["rev-parse", "HEAD"]);
    p.ok(&["deps", "install"]);
    p.remove("../outer");
    p.remove("../inner");
    p.ok(&["build", "--release", "--report", "--no-provision"]);
    let report = "build/release/build-report.json";
    let result = read_json(p.dir.join(report));
    assert_eq!(result["source_dependencies"]["inner"]["commit"], pin);
    p.ok(&["build", "--release", "--frozen", report]);
    p.ok(&["run", "--release"]);
    p.write(
        "src/thirdparty/.easypp/inner/src/inner.c",
        "#error changed\n",
    );
    let err = p.fails(&["build", "--release", "--frozen", report]);
    assert!(
        err.contains("outer -> inner") && err.contains("modified dependency"),
        "{err}"
    );
}

#[test]
fn transitive_local_sources_share_refresh_override_and_leave_the_graph() {
    let p = Project::temporary("nested-local");
    p.write(
        "src/bin/check.c",
        "#include <stdio.h>\n#include <value.h>\nint main(void){printf(\"value=%d\\n\",VALUE);}\n",
    )
    .write(
        "src/libs/port/easypp.conf",
        "[dependencies]\nleft={path='../../../../left'}\n",
    )
    .write(
        "src/thirdparty/vendor/easypp.conf",
        "[dependencies]\nright={path='../../../../right'}\n",
    )
    .write(
        "../left/easypp.conf",
        "[dependencies]\nshared={path='../shared'}\n",
    )
    .write(
        "../right/easypp.conf",
        "[dependencies]\nshared={path='../shared'}\n",
    )
    .write("../shared/include/value.h", "#define VALUE 11\n");
    p.ok(&["deps", "install"]);
    assert!(
        p.ok(&["run", "--release", "--no-provision"])
            .contains("value=11")
    );
    p.write("../shared/include/value.h", "#define VALUE 22\n");
    assert!(
        p.fails(&["build", "--no-provision"])
            .contains("out of date")
    );
    assert!(p.ok(&["run", "--release"]).contains("value=22"));

    p.write(
        "../right/easypp.conf",
        "[dependencies]\nshared={path='../alternate'}\n",
    );
    let err = p.fails(&["build"]);
    assert!(
        err.contains("conflicting source")
            && err.contains("left -> shared")
            && err.contains("right -> shared"),
        "{err}"
    );
    p.write(
        "easypp.conf",
        "[dependencies]\nshared={path='../override'}\n",
    )
    .write("../override/include/value.h", "#define VALUE 33\n");
    assert!(p.ok(&["run", "--release"]).contains("value=33"));
    p.write("easypp.conf", "")
        .write(
            "../left/easypp.conf",
            "[dependencies]\nright={path='../right'}\n",
        )
        .write(
            "../right/easypp.conf",
            "[dependencies]\nleft={path='../left'}\n",
        );
    assert!(
        p.fails(&["deps", "install"])
            .contains("left -> right -> left")
    );
    p.remove("src/libs/port");
    p.remove("src/thirdparty/vendor");
    assert!(p.fails(&["build", "--release"]).contains("value.h"));
}

#[test]
fn git_manifests_cannot_import_host_files_without_a_root_override() {
    let p = Project::temporary("nested-unsafe");
    p.write("src/bin/main.c", "int main(void){}\n")
        .write(
            "easypp.conf",
            "[dependencies]\nlib={git='../lib',tag='v1'}\n",
        )
        .write(
            "../lib/easypp.conf",
            "[dependencies]\ninput={path='../private'}\n",
        )
        .write("../private/secret", "private");
    let git = |args: &[&str]| git_in(&p.dir.join("../lib"), args);
    git(&["init", "-q"]);
    git(&["add", "."]);
    git(&["commit", "-qm", "initial"]);
    git(&["tag", "v1"]);
    assert!(p.fails(&["deps", "install"]).contains("lib -> input"));
    assert!(!p.exists("src/thirdparty/.easypp/input"));
    p.write(
        "easypp.conf",
        "[dependencies]\nlib={git='../lib',tag='v1'}\ninput={path='../public'}\n",
    )
    .write("../public/include/public.h", "/* public */");
    p.ok(&["deps", "install"]);
    assert!(p.exists("src/thirdparty/.easypp/input/include/public.h"));
}

#[test]
fn interrupted_graph_publication_recovers_the_previous_copies_offline() {
    let p = Project::temporary("source-recovery");
    p.write(
        "src/bin/check.c",
        "#include <a.h>\n#include <b.h>\nint main(void){return A+B!=42;}\n",
    )
    .write(
        "easypp.conf",
        "[dependencies]\na={path='../a'}\nb={path='../b'}\n",
    )
    .write("../a/include/a.h", "#define A 11\n")
    .write("../b/include/b.h", "#define B 31\n");
    p.ok(&["build", "--release", "--report"]);
    let cache = p.dir.join("src/thirdparty/.easypp");
    // Simulate an interrupted update. One replacement was published, the
    // second stopped after the backup, and a new dependency was added.
    let mut journal = serde_json::Map::new();
    for (name, replacement) in [("a", "b"), ("b", "a"), ("fresh", "a")] {
        let scratch = format!(".update-{name}");
        let dir = cache.join(&scratch);
        fs::create_dir(&dir).unwrap();
        if name != "fresh" {
            fs::rename(cache.join(name), dir.join("old")).unwrap();
        }
        let src = if replacement == "b" {
            cache.join("b")
        } else {
            cache.join(".update-a/old")
        };
        let dest = if name == "b" {
            dir.join("new")
        } else {
            cache.join(name)
        };
        let marker = ".easypp-source.json";
        fs::create_dir_all(dest.join("include")).unwrap();
        fs::copy(src.join(marker), dest.join(marker)).unwrap();
        let header = format!("include/{replacement}.h");
        fs::copy(src.join(&header), dest.join(&header)).unwrap();
        let record = read_json(src.join(marker));
        journal.insert(
            name.into(),
            serde_json::json!({"scratch": scratch, "record": record, "existed": name != "fresh"}),
        );
    }
    let pending = cache.join(".pending.json");
    let mut invalid = journal.clone();
    invalid["fresh"]["scratch"] = ".update-fresh/..".into();
    fs::write(&pending, serde_json::to_vec(&invalid).unwrap()).unwrap();
    assert!(
        p.fails(&["deps", "install"])
            .contains("invalid dependency recovery path")
    );
    fs::write(&pending, serde_json::to_vec(&journal).unwrap()).unwrap();
    assert!(
        p.fails(&["info", "--check", "--release"])
            .contains("interrupted dependency update")
    );
    let edited = cache.join("fresh/include/a.h");
    fs::write(&edited, "local edits").unwrap();
    assert!(
        p.fails(&["build", "--no-provision"])
            .contains("modified dependency")
    );
    assert_eq!(fs::read_to_string(&edited).unwrap(), "local edits");
    assert!(cache.join("a/include/b.h").exists() && pending.exists());
    fs::write(edited, "#define A 11\n").unwrap();
    // The first step of a previous rollback can also have completed.
    fs::rename(cache.join("a"), cache.join(".update-a/new")).unwrap();
    p.ok(&[
        "build",
        "--release",
        "--frozen",
        "build/release/build-report.json",
    ]);
    assert!(!pending.exists() && !cache.join("fresh").exists());
    p.ok(&["run", "--release", "--no-provision"]);
}

#[test]
fn failed_transitive_update_keeps_the_last_working_graph_offline() {
    let p = Project::temporary("source-update");
    let stable = "[dependencies]\nlib={path='../stable'}\n";
    p.write(
        "src/bin/check.c",
        "#include <version.h>\nint main(void){return VERSION!=1;}\n",
    )
    .write("../stable/include/version.h", "#define VERSION 1\n")
    .write("easypp.conf", stable);
    p.ok(&["build", "--release", "--report"]);
    p.write("easypp.conf", "[dependencies]\nlib={path='../next'}\n")
        .write("../next/include/version.h", "#define VERSION 2\n")
        .write(
            "../next/easypp.conf",
            "[dependencies]\na={path='../a'}\nz={path='../missing'}\n",
        )
        .write("../a/include/a.h", "/* new dependency */\n");
    let err = p.fails(&["deps", "install"]);
    assert!(err.contains("lib -> z"), "{err}");
    assert!(!p.exists("src/thirdparty/.easypp/a"));
    p.write("easypp.conf", stable);
    p.ok(&[
        "build",
        "--release",
        "--frozen",
        "build/release/build-report.json",
    ]);
    p.ok(&["run", "--release", "--no-provision"]);
}

const CONAN_INSTALLER: &str = r#"#!/bin/sh
if [ "$1" = --version ]; then echo "Conan version 2.8.0"; exit 0; fi
if [ "$1" = profile ]; then exit 0; fi
while [ "$1" != "--output-folder" ]; do shift || exit 1; done
mkdir -p "$2"
"#;

#[test]
fn inline_packages_merge_reachable_libraries_and_check_freshness_offline() {
    for (provider, manifest, first, second, script) in [
        (
            "vcpkg",
            "vcpkg.json",
            "fmt",
            "zlib",
            "#!/bin/sh\ntest -f vcpkg.json\n",
        ),
        (
            "spack",
            "spack.yaml",
            "hdf5+mpi",
            "zlib@1.3",
            "#!/bin/sh\nmkdir -p .spack-env/view\necho '# compiler settings' >> spack.yaml\n",
        ),
        (
            "conan",
            "conanfile.txt",
            "fmt/11",
            "zlib/1.3",
            CONAN_INSTALLER,
        ),
    ] {
        let p = Project::temporary(provider);
        let config = format!("[packages]\n{provider} = ['{first}']\n");
        p.write("src/bin/main.c", "int main(void) { return 0; }\n")
            .write(
                "easypp.conf",
                &format!("{config}[dependencies]\nlib={{path='../lib'}}\n"),
            )
            .write("../lib/include/empty.h", "")
            .write(
                "../lib/easypp.conf",
                &format!("[packages]\n{provider}=['{second}', '{first}']\n"),
            );
        fixture(&p, provider, script);
        p.remove("src/bin/check.c");
        assert_ok(
            &p,
            &["deps", "add", &format!("--{provider}"), first, "--release"],
        );
        assert!(
            fs::read_to_string(p.dir.join("easypp.conf"))
                .unwrap()
                .starts_with(&config)
        );
        let generated = format!("build/deps/{manifest}");
        let bytes = fs::read_to_string(p.dir.join(&generated)).unwrap();
        assert_eq!(bytes.matches(first).count(), 1);
        assert!(bytes.contains(second), "{bytes}");
        assert!(!p.exists(manifest));
        p.remove(&format!("tools/{provider}"));
        assert_ok(&p, &["build", "--no-provision", "--release"]);
        p.write("easypp.conf", &config);
        assert_stale(
            &p,
            if provider == "conan" {
                "Conan"
            } else if provider == "spack" {
                "Spack"
            } else {
                "vcpkg"
            },
        );
        assert_eq!(fs::read_to_string(p.dir.join(generated)).unwrap(), bytes);
    }
}

#[test]
fn conan_option_cannot_replace_another_providers_manifest() {
    let p = Project::temporary("deps-provider-flag");
    let manifest = "build/deps/spack.yaml";
    p.write("src/bin/main.c", "int main() {}\n")
        .write("easypp.conf", "[packages]\nspack = ['fmt']\n")
        .write(manifest, "previous environment");
    let error = p.fails(&["deps", "install", "--build-missing"]);
    assert!(
        error.contains("--build-missing requires a Conan project"),
        "{error}"
    );
    assert_eq!(
        fs::read_to_string(p.dir.join(manifest)).unwrap(),
        "previous environment"
    );
}

#[test]
fn deps_add_preserves_project_settings_and_only_publishes_successful_edits() {
    let p = Project::temporary("edit-packages");
    fixture(&p, "spack", "#!/bin/sh\nmkdir -p .spack-env/view\n");
    let settings = "# keep this\nversion = '1.0'\n";
    p.write(
        "easypp.conf",
        &format!("{settings}[packages]\nspack = ['zlib@1.2'] # compression\n"),
    );
    assert_ok(&p, &["deps", "add", "--spack", "zlib@1.3", "hdf5+mpi"]);
    let read = || fs::read_to_string(p.dir.join("easypp.conf")).unwrap();
    let edited = read();
    assert!(
        edited.starts_with(settings) && edited.contains("# compression"),
        "{edited}"
    );
    assert_eq!(edited.matches("zlib").count(), 1);
    assert!(edited.contains("zlib@1.3") && edited.contains("hdf5+mpi"));
    p.write("tools/spack", "#!/bin/sh\nexit 1\n");
    assert!(
        !invoke(&p, &["deps", "add", "--spack", "fmt"])
            .status
            .success()
    );
    assert_eq!(read(), edited);
    assert!(
        text(&invoke(&p, &["deps", "add", "--spack", "--conan", "fmt"]))
            .contains("cannot be used with")
    );
}

#[test]
fn package_declarations_reject_conflicts_before_installation() {
    let p = Project::new("declarations");
    for (entry, expected) in [
        ("conan=['fmt/10','fmt/11']", "conflicting Conan"),
        ("vcpkg=['fmt']\nspack=['zlib']", "one package provider"),
        ("conan=['bad']", "invalid Conan"),
        ("vcpkg=['--triplet=bad']", "invalid vcpkg"),
    ] {
        p.write("easypp.conf", &format!("[packages]\n{entry}"));
        let err = p.fails(&["deps", "install"]);
        assert!(err.contains(expected), "{err}");
    }
    p.write("easypp.conf", "[packages]\nconan=['fmt/11']")
        .write("conanfile.txt", "[requires]\nfmt/10\n");
    assert!(p.fails(&["build"]).contains("use either conanfile.txt"));
    assert!(!p.exists("build/deps"));
}

#[test]
fn mxe_uses_qualified_recipes_and_target_tools_without_host_packages() {
    use std::os::unix::fs::PermissionsExt;
    if !have("clang") || !have("ld.lld") {
        return;
    }
    let p = Project::temporary("mxe");
    let triple = "x86_64-w64-mingw32.static";
    let config = |spec: &str| {
        format!("[packages]\nconan=['native/1']\n[target.\"{triple}\".packages]\nmxe=['{spec}']\n")
    };
    let run = |args: &[&str]| {
        command(&p, args)
            .args(["--target", triple])
            .env("MXE_ROOT", p.dir.join("sdk"))
            .output()
            .unwrap()
    };
    p.write("src/bin/probe.c", "#include <sample.h>\n#ifndef FROM_MXE\n#error wrong pkg-config\n#endif\nvoid entry(void) {}\n")
        .write("easypp.conf", &config("clean=bad"))
        .write("sdk/Makefile", "sample~$(MXE_TARGETS):\n\tmkdir -p usr/$(MXE_TARGETS)/installed\n\ttouch usr/$(MXE_TARGETS)/installed/sample\n\techo $@ >> calls\n");
    assert!(text(&run(&["deps", "install"])).contains("invalid MXE"));
    p.write("easypp.conf", &config("sample"));
    assert!(text(&run(&["build", "--no-provision"])).contains("Provisioning is disabled"));
    assert!(!p.exists("sdk/calls"));
    let prefix = format!("sdk/usr/{triple}");
    p.write(&format!("{prefix}/include/sample.h"), "").write(
        &format!("{prefix}/lib/pkgconfig/sample.pc"),
        "Name: sample\nVersion: 1\nDescription: fixture\n",
    );
    for (name, body) in [
        ("gcc", "exec clang --target=x86_64-w64-mingw32 \"$@\""),
        ("g++", "exec clang++ --target=x86_64-w64-mingw32 \"$@\""),
        (
            "pkg-config",
            r#"case "$1" in
--cflags) echo "-I$MXE_ROOT/usr/x86_64-w64-mingw32.static/include -DFROM_MXE";;
--libs) echo "-nostdlib -fuse-ld=lld -Wl,--entry,entry";;
esac"#,
        ),
    ] {
        let path = format!("sdk/usr/bin/{triple}-{name}");
        p.write(&path, &format!("#!/bin/sh\n{body}\n"));
        fs::set_permissions(p.dir.join(path), fs::Permissions::from_mode(0o755)).unwrap();
    }
    p.write("easypp.conf", "[packages]\nconan=['native/1']\n");
    let add = run(&["deps", "add", "--mxe", "sample"]);
    assert!(add.status.success(), "{}", text(&add));
    let edited = fs::read_to_string(p.dir.join("easypp.conf")).unwrap();
    assert!(
        edited.contains("native/1") && edited.contains(&format!("[target.\"{triple}\".packages]")),
        "{edited}"
    );
    let out = run(&["build", "-v", "--report"]);
    assert!(out.status.success(), "{}", text(&out));
    let target =
        easypp_core::cross::Target::new(triple.into(), Some(p.dir.join(&prefix)), false).unwrap();
    let debug = p.dir.join(target.build_dir()).join("debug");
    assert!(
        fs::read(debug.join("bin/probe.exe"))
            .unwrap()
            .starts_with(b"MZ")
    );
    let report = debug.join("build-report.json");
    let data = read_json(&report);
    assert_eq!(data["dependencies"][0]["provider"], "mxe");
    let out = run(&[
        "build",
        "--no-provision",
        "--frozen",
        report.to_str().unwrap(),
    ]);
    assert!(
        out.status.success() && !text(&out).contains("Compiling"),
        "{}",
        text(&out)
    );
    assert_eq!(
        fs::read_to_string(p.dir.join("sdk/calls")).unwrap(),
        format!("sample~{triple}\n")
    );
    assert!(!p.exists("build/deps/conanfile.txt"));
}

#[test]
fn inherited_manifests_require_installation_in_the_selected_environment() {
    for (provider, manifest, body) in [
        ("conan", "conanfile.txt", CONAN_INSTALLER),
        ("vcpkg", "vcpkg.json", "#!/bin/sh\ntest -f vcpkg.json\n"),
        (
            "spack",
            "spack.yaml",
            "#!/bin/sh\nmkdir -p .spack-env/view\n",
        ),
    ] {
        let p = Project::temporary(provider);
        fixture(&p, provider, body);
        p.write("src/bin/check.c", "int main(void) { return 0; }\n")
            .write("easypp.conf", "[environment.lab]\n")
            .write(
                manifest,
                if provider == "conan" {
                    "[requires]\nfmt/11\n"
                } else {
                    "{}\n"
                },
            );
        let offline = ["build", "--no-provision", "--environment", "lab"];
        assert_ok(&p, &["deps", "install", "--environment", "local"]);
        let missing = invoke(&p, &offline);
        assert!(
            text(&missing).contains("deps install --environment lab"),
            "{provider}: {}",
            text(&missing)
        );
        assert_ok(&p, &["deps", "install", "--environment", "lab"]);
        assert_ok(&p, &["clean", "--environment", "local"]);
        assert_ok(&p, &offline);
        assert!(
            !invoke(&p, &["build", "--no-provision", "--environment", "local"])
                .status
                .success()
        );
    }
}

#[test]
fn profiles_choose_one_provider_and_keep_installations_and_reports_separate() {
    let p = Project::temporary("environment");
    fixture(&p, "vcpkg", "#!/bin/sh\ntest -f vcpkg.json\n");
    fixture(&p, "spack", "#!/bin/sh\nmkdir -p .spack-env/view\n");
    p.remove("src/bin/check.c");
    p.write("src/bin/main.c", "int main(void){return 0;}\n")
        .write(
            "easypp.conf",
            r#"
[packages]
vcpkg = ["fmt"]
[environment.hpc.packages]
spack = ["zlib"]
[environment.lab]
[dependencies]
helper = {path="../helper"}
"#,
        )
        .write("../helper/include/helper.h", "")
        .write(
            "../helper/easypp.conf",
            "[packages]\nvcpkg=['libpng']\n[environment.hpc.packages]\nspack=['hdf5+mpi']\n",
        );
    let run = |args: &[&str]| {
        let mut cmd = command(&p, args);
        cmd.env_remove("LMOD_CMD")
            .env_remove("SLURM_JOB_ID")
            .env_remove("EASYPP_ENVIRONMENT");
        cmd
    };
    let ok = |cmd: &mut Command| {
        let out = cmd.output().unwrap();
        assert!(out.status.success(), "{}", text(&out));
    };
    let build = ["build", "--release", "--report"];
    ok(&mut run(&build));
    assert!(p.exists("build/deps/vcpkg.json"));
    assert!(!p.exists("build/environment"));
    ok(run(&build).env("SLURM_JOB_ID", "123"));
    let spack = "build/environment/hpc/deps/spack.yaml";
    assert!(
        fs::read_to_string(p.dir.join(spack))
            .unwrap()
            .contains("hdf5+mpi")
    );
    let report = "build/environment/hpc/release/build-report.json";
    let recorded = read_json(p.dir.join(report));
    assert_eq!(recorded["environment"], "hpc");
    ok(run(&build)
        .env("SLURM_JOB_ID", "123")
        .env("EASYPP_ENVIRONMENT", "lab"));
    assert!(p.exists("build/environment/lab/deps/vcpkg.json"));
    ok(
        run(&["deps", "add", "--spack", "fmt", "--environment", "hpc"])
            .env("EASYPP_ENVIRONMENT", "lab"),
    );
    let conf = fs::read_to_string(p.dir.join("easypp.conf")).unwrap();
    assert!(conf.contains("spack = [\"zlib\", \"fmt\"]"), "{conf}");
    p.remove("build/deps/vcpkg.json");
    let missing = run(&[
        "build",
        "--release",
        "--environment",
        "local",
        "--no-provision",
    ])
    .env("EASYPP_ENVIRONMENT", "hpc")
    .output()
    .unwrap();
    assert!(
        !missing.status.success()
            && text(&missing).contains("easypp deps install --environment local --release"),
        "{}",
        text(&missing)
    );
    ok(
        run(&["deps", "install", "--environment", "local", "--release"])
            .env("EASYPP_ENVIRONMENT", "hpc"),
    );
    p.remove("tools/spack");
    ok(run(&[
        "build",
        "--release",
        "--environment",
        "local",
        "--no-provision",
    ])
    .env("EASYPP_ENVIRONMENT", "hpc")
    .env("LMOD_CMD", "/missing"));
    let frozen = run(&["build", "--release", "--frozen", report])
        .output()
        .unwrap();
    assert!(
        !frozen.status.success() && text(&frozen).contains("environment"),
        "{}",
        text(&frozen)
    );
    let unknown = run(&["build", "--environment", "../bad"]).output().unwrap();
    assert!(!unknown.status.success() && text(&unknown).contains("unknown environment"));
    p.remove(spack);
    let stale = run(&["build", "--environment", "hpc", "--no-provision"])
        .output()
        .unwrap();
    assert!(
        !stale.status.success()
            && text(&stale).contains("Spack")
            && text(&stale).contains("easypp deps install --environment hpc"),
        "{}",
        text(&stale)
    );
    ok(&mut run(&["clean", "--environment", "lab"]));
    assert!(!p.exists("build/environment/lab"));
    assert!(p.exists(report) && p.exists("build/deps/vcpkg.json"));
    ok(&mut run(&["clean", "--environment", "local"]));
    assert!(p.exists(report) && !p.exists("build/deps"));
    ok(&mut run(&["clean"]));
    assert!(!p.exists("build"));
}

#[test]
fn cmake_export_leaves_source_dependency_copies_unmodified() {
    let p = Project::temporary("source-export");
    p.write(
        "src/tests/check.c",
        "#include <twice.h>\nint main(void) { return twice(2) != 4; }\n",
    )
    .write("easypp.conf", "[dependencies]\ntwice = {path='../lib'}\n")
    .write("../lib/include/twice.h", "int twice(int x);\n")
    .write(
        "../lib/src/twice.c",
        "#include \"twice.h\"\nint twice(int x) { return 2 * x; }\n",
    );
    p.ok(&["test"]);
    p.ok(&["export-cmake"]);
    assert!(!p.exists("src/thirdparty/.easypp/twice/CMakeLists.txt"));
    assert!(p.exists("cmake/thirdparty/twice/CMakeLists.txt"));
    let src = fs::read_to_string(p.dir.join("src/CMakeLists.txt")).unwrap();
    assert!(
        src.contains(
            "add_subdirectory(\"${PROJECT_SOURCE_DIR}/cmake/thirdparty/twice\" \"thirdparty/.easypp/twice\")"
        ),
        "{src}"
    );
    // The verified copy still matches, so easypp keeps building.
    assert!(p.ok(&["test"]).contains("1 passed; 0 failed"));
    if have("cmake") {
        let build = p.dir.join("build-cmake");
        let configure = Command::new("cmake")
            .arg("-S")
            .arg(&p.dir)
            .arg("-B")
            .arg(&build)
            .output()
            .unwrap();
        assert!(configure.status.success(), "{}", text(&configure));
        let compile = Command::new("cmake")
            .arg("--build")
            .arg(&build)
            .output()
            .unwrap();
        assert!(compile.status.success(), "{}", text(&compile));
    }
}
