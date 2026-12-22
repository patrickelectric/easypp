use super::support::*;
use std::os::unix::fs::symlink;

#[test]
fn stages_a_runnable_package_without_installing_into_home() {
    let project = Project::temporary("stage-package");
    project
        .write(
            "src/libs/answer/answer.hpp",
            "#include \"detail/offset.inl\"\nint answer();\n",
        )
        .write(
            "src/libs/answer/detail/offset.inl",
            "inline constexpr int offset = 1;\n",
        )
        .write(
            "src/libs/answer/answer.cpp",
            "int answer() { return 42; }\n",
        )
        .write(
            "src/bin/demo.cpp",
            "#include \"answer/answer.hpp\"\nint main() { return answer() != 42; }\n",
        )
        .write("data/demo.desktop", "[Desktop Entry]\nName=Demo\n");
    let home = project.dir.join("home");
    let stage = project.dir.join("package root");
    let mut command = Command::new(easypp());
    command
        .current_dir(&project.dir)
        .env("HOME", &home)
        .env("DESTDIR", &stage)
        .args([
            "install",
            "--release",
            "--linkage",
            "shared",
            "--prefix",
            "/usr",
        ]);
    let output = command.output().unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let prefix = stage.join("usr");
    let program = prefix.join("bin/demo");
    assert!(Command::new(program).status().unwrap().success());
    assert!(prefix.join("lib/libanswer.so").is_file());
    assert!(prefix.join("share/applications/demo.desktop").is_file());
    let entries: Vec<_> = fs::read_dir(&prefix).unwrap().collect();
    assert_eq!(entries.len(), 4, "{entries:?}");
    assert!(prefix.join("include/answer/detail/offset.inl").is_file());
    assert!(!prefix.join("include/answer/answer.cpp").exists());
    assert!(!home.join("easypp").exists());
    assert!(!stage.join("usr/local").exists());

    let collision = command.output().unwrap();
    assert!(!collision.status.success());
    assert!(
        text(&collision).contains("pass --override"),
        "{}",
        text(&collision)
    );
    project.write("data/demo.desktop", "[Desktop Entry]\nName=Updated\n");
    let updated = command.arg("--override").output().unwrap();
    assert!(updated.status.success(), "{}", text(&updated));
    assert_eq!(
        fs::read_to_string(prefix.join("share/applications/demo.desktop")).unwrap(),
        "[Desktop Entry]\nName=Updated\n"
    );

    project.remove("src");
    project.remove("build");
    let consumer = Project::temporary("staged-library-consumer");
    consumer.write(
        "client.cpp",
        "#include <answer/answer.hpp>\nint main() { return answer() + offset != 43; }\n",
    );
    let client = consumer.dir.join("client");
    let output = easypp_core::toolchain::host(easypp_core::source::Lang::Cpp)
        .command()
        .current_dir(&consumer.dir)
        .arg("client.cpp")
        .arg("-I")
        .arg(prefix.join("include"))
        .arg("-L")
        .arg(prefix.join("lib"))
        .args(["-lanswer", "-o"])
        .arg(&client)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    let output = Command::new(client)
        .env("LD_LIBRARY_PATH", prefix.join("lib"))
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    check_library_consumers(&prefix, "p", &["answer"], None);
}

#[test]
fn exported_and_native_installs_use_one_namespace_for_all_libraries() {
    let mut project = Project::temporary("project-package");
    project.dir.set_file_name("imagekit");
    project
        .write("easypp.conf", "version = \"0.1.7\"\n")
        .write(
            "src/libs/answer/answer.hpp",
            "#include <detail/offset.hpp>\nint answer();\n",
        )
        .write(
            "src/libs/detail/offset.hpp",
            "#include <vendor/vendor.hpp>\ninline constexpr int offset = vendor_offset;\n",
        )
        .write(
            "src/thirdparty/vendor/include/vendor/vendor.hpp",
            "inline constexpr int vendor_offset = 1;\n",
        )
        .write(
            "src/thirdparty/vendor/vendor.cpp",
            "int vendor() { return 1; }\n",
        )
        .write(
            "src/thirdparty/unused/unused.cpp",
            "int unused() { return 2; }\n",
        )
        .write("src/libs/base/base.hpp", "int base();\n")
        .write("src/libs/base/base.cpp", "int base() { return 42; }\n")
        .write(
            "src/libs/answer/answer.cpp",
            "#include \"answer.hpp\"\n#include <base/base.hpp>\nint answer() { return base(); }\n",
        );
    for (linkage, ext) in [("static", "a"), ("shared", "so")] {
        let check_install = |prefix: &Path| {
            assert!(prefix.join(format!("lib/libbase.{ext}")).is_file());
            assert!(prefix.join(format!("lib/libvendor.{ext}")).is_file());
            assert!(!prefix.join(format!("lib/libunused.{ext}")).exists());
            check_library_consumers(prefix, "imagekit", &["answer", "base"], Some("0.1.7"));
        };
        let native_prefix = project.dir.join("initial native prefix");
        let output = Command::new(easypp())
            .args(["install", "--release", "--linkage", linkage, "--prefix"])
            .arg(&native_prefix)
            .env_remove("DESTDIR")
            .current_dir(&project.dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        let relocated = project
            .dir
            .join(format!("relocated native {linkage} prefix"));
        fs::rename(&native_prefix, &relocated).unwrap();
        check_install(&relocated);

        if have("cmake") && have("ninja") {
            project.ok(&["export-cmake", "--force", "--linkage", linkage]);
            assert!(
                fs::read_to_string(project.dir.join("CMakeLists.txt"))
                    .unwrap()
                    .contains("project(imagekit VERSION 0.1.7 ")
            );
            let cmake_prefix = project.dir.join("initial cmake prefix");
            let prefix_arg = format!("-DCMAKE_INSTALL_PREFIX={}", cmake_prefix.display());
            let build = format!("cmake-build-{linkage}");
            for args in [
                &[
                    "-S",
                    ".",
                    "-B",
                    &build,
                    "-G",
                    "Ninja",
                    "-DCMAKE_BUILD_TYPE=Release",
                    "-DCMAKE_INSTALL_LIBDIR=lib",
                    &prefix_arg,
                ][..],
                &["--build", &build],
                &["--install", &build],
            ] {
                run_cmake(&project.dir, args);
            }
            let relocated = project
                .dir
                .join(format!("relocated cmake {linkage} prefix"));
            fs::rename(&cmake_prefix, &relocated).unwrap();
            check_install(&relocated);
        }
    }
}

#[test]
fn openmp_c_library_builds_and_exports_to_c_only_consumers() {
    if !["cmake", "ninja", "gcc", "g++"].into_iter().all(have) {
        return;
    }
    let project = Project::temporary("openmp-c");
    project
        .write(
            "src/libs/parallel/threads.h",
            "#include <omp.h>\n#ifndef _OPENMP\n#error Missing OpenMP flags\n#endif\nint threads(void);\n",
        )
        .write(
            "src/libs/parallel/threads.c",
            "#include \"threads.h\"\nint threads(void) { return omp_get_max_threads(); }\n",
        )
        .write(
            "client/main.c",
            "#include <parallel/threads.h>\nint main(void) { return threads() < 1; }\n",
        )
        .write(
            "client/CMakeLists.txt",
            r#"cmake_minimum_required(VERSION 3.25)
project(client LANGUAGES C)
find_package(p CONFIG REQUIRED)
add_executable(client main.c)
target_link_libraries(client PRIVATE p::parallel)
"#,
        );
    let dir = &project.dir;
    let configure = |source: &str, build: &str, option: &str| {
        let args = [
            "-S",
            source,
            "-B",
            build,
            "-G",
            "Ninja",
            "-DCMAKE_C_COMPILER=gcc",
            "-DCMAKE_BUILD_TYPE=Release",
            option,
        ];
        run_cmake(dir, &args);
        run_cmake(dir, &["--build", build]);
    };
    project.ok(&["export-cmake"]);
    configure(".", "out", "-DCMAKE_CXX_COMPILER=g++");
    run_cmake(dir, &["--install", "out", "--prefix", "exported"]);

    let install = Command::new(easypp())
        .current_dir(dir)
        .env_remove("DESTDIR")
        .env("CC", "gcc")
        .args(["install", "--release", "--prefix"])
        .arg(dir.join("native"))
        .output()
        .unwrap();
    assert!(install.status.success(), "{}", text(&install));

    for prefix in ["exported", "native"] {
        let build = format!("consumer-{prefix}");
        let path = format!("-DCMAKE_PREFIX_PATH={}", dir.join(prefix).display());
        configure("client", &build, &path);
        assert!(
            Command::new(dir.join(build).join("client"))
                .status()
                .unwrap()
                .success()
        );
    }
}

fn run_cmake(dir: &Path, args: &[&str]) {
    let output = Command::new("cmake")
        .args(args)
        .current_dir(dir)
        .env("CC", "clang")
        .env("CXX", "clang++")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "cmake {args:?}:\n{}",
        text(&output)
    );
}

fn check_library_consumers(
    prefix: &Path,
    package: &str,
    libraries: &[&str],
    version: Option<&str>,
) {
    let pc = fs::read_to_string(prefix.join("lib/pkgconfig/answer.pc")).unwrap();
    assert!(
        pc.lines()
            .any(|line| line == format!("Version: {}", version.unwrap_or("0"))),
        "{pc}"
    );
    assert!(
        prefix
            .join(format!("lib/cmake/{package}/{package}Config.cmake"))
            .is_file()
    );
    let consumer = Project::temporary("package-consumer");
    consumer.write(
        "main.cpp",
        "#include <answer/answer.hpp>\nint main() { return answer() + offset != 43; }\n",
    );
    if have("pkg-config") {
        let output = Command::new("pkg-config")
            .args(["--cflags", "--libs", "answer"])
            .env("PKG_CONFIG_PATH", prefix.join("lib/pkgconfig"))
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        let flags = String::from_utf8(output.stdout).unwrap();
        let output = Command::new("sh")
            .arg("-c")
            .arg(format!("clang++ main.cpp {} -o pc_client", flags.trim()))
            .current_dir(&consumer.dir)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", text(&output));
        assert!(
            Command::new(consumer.dir.join("pc_client"))
                .env("LD_LIBRARY_PATH", prefix.join("lib"))
                .status()
                .unwrap()
                .success()
        );
    }
    if have("cmake") && have("ninja") {
        let targets = libraries
            .iter()
            .map(|name| format!("{package}::{name}"))
            .collect::<Vec<_>>()
            .join(" ");
        let version_args = version.map_or_else(String::new, |version| format!("{version} EXACT "));
        let check_version = version.map_or_else(String::new, |_| format!(
            "find_package({package} 99.0 EXACT CONFIG QUIET)\nif({package}_FOUND)\n  message(FATAL_ERROR \"accepted an incompatible version\")\nendif()"
        ));
        consumer.write(
            "CMakeLists.txt",
            &format!(
                r#"
cmake_minimum_required(VERSION 3.25)
project(consumer LANGUAGES CXX)
{check_version}
find_package({package} {version_args}CONFIG REQUIRED)
add_executable(cmake_client main.cpp)
target_link_libraries(cmake_client PRIVATE {targets})
"#
            ),
        );
        let prefix = format!("-DCMAKE_PREFIX_PATH={}", prefix.display());
        run_cmake(
            &consumer.dir,
            &["-S", ".", "-B", "build", "-G", "Ninja", &prefix],
        );
        run_cmake(&consumer.dir, &["--build", "build"]);
        assert!(
            Command::new(consumer.dir.join("build/cmake_client"))
                .status()
                .unwrap()
                .success()
        );
    }
}

#[test]
fn header_only_libraries_install_upgrade_and_uninstall() {
    let project = Project::temporary("install-headers");
    project
        .write(
            "src/libs/units/old.hpp",
            "inline int units() { return 1; }\n",
        )
        .write("src/libs/units/.private/hidden.hpp", "")
        .write("src/libs/units/README.md", "Project notes\n")
        .write("src/thirdparty/vendor/include/vendor/config.hpp", "")
        .write("elsewhere/external.hpp", "");
    symlink(
        project.dir.join("elsewhere"),
        project.dir.join("src/libs/units/linked"),
    )
    .unwrap();
    let prefix = project.dir.join("prefix");
    let install = || {
        let mut command = Command::new(easypp());
        command
            .current_dir(&project.dir)
            .env_remove("DESTDIR")
            .args(["install", "--prefix"])
            .arg(&prefix);
        command
    };
    let installed = install().output().unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    let includes = prefix.join("include");
    assert!(includes.join("units/old.hpp").is_file());
    for path in [
        "units/.private",
        "units/README.md",
        "units/linked",
        "vendor",
    ] {
        assert!(!includes.join(path).exists(), "{path}");
    }
    assert!(!prefix.join("lib/libunits.a").exists());
    assert!(prefix.join("lib/pkgconfig/units.pc").is_file());
    assert!(prefix.join("lib/cmake/p/pConfig.cmake").is_file());

    fs::rename(
        project.dir.join("src/libs/units/old.hpp"),
        project.dir.join("src/libs/units/new.hpp"),
    )
    .unwrap();
    let upgraded = install().arg("--override").output().unwrap();
    assert!(upgraded.status.success(), "{}", text(&upgraded));
    assert!(!includes.join("units/old.hpp").exists());
    assert!(includes.join("units/new.hpp").is_file());

    let removed = Command::new(easypp())
        .current_dir(&project.dir)
        .env_remove("DESTDIR")
        .args(["uninstall", "--prefix"])
        .arg(&prefix)
        .output()
        .unwrap();
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(!includes.join("units/new.hpp").exists());
    assert!(!prefix.join("lib/pkgconfig/units.pc").exists());
    assert!(!prefix.join("lib/cmake/p/pConfig.cmake").exists());
}

#[test]
fn uninstall_can_be_interrupted_while_waiting_for_a_busy_prefix() {
    let p = Project::temporary("busy-prefix");
    p.write("src/bin/demo.c", "int main(void) { return 0; }\n");
    let prefix = p.dir.join("prefix");
    fs::create_dir(&prefix).unwrap();
    let held = fs::File::open(&prefix).unwrap();
    held.lock().unwrap();
    // Send SIGTERM while we still hold the lock. Bound a stuck waiter with SIGKILL.
    let output = Command::new("timeout")
        .args(["--preserve-status", "-k", "2", "1"])
        .arg(easypp())
        .current_dir(&p.dir)
        .env_remove("DESTDIR")
        .args(["uninstall", "--prefix"])
        .arg(&prefix)
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "{}", text(&output));
    assert!(text(&output).contains("installation interrupted"));
}

#[test]
fn project_root_can_also_be_the_installation_prefix() {
    let p = Project::temporary("install-at-root");
    p.write("src/bin/demo.c", "int main(void) { return 0; }\n");
    for (action, staged) in [("install", false), ("uninstall", false), ("install", true)] {
        // Bound the regression where the installer waited for its own project lock.
        let mut command = Command::new("timeout");
        command
            .args(["-k", "2", "10"])
            .arg(easypp())
            .current_dir(p.dir.join("src/bin"))
            .arg(action);
        if action == "install" {
            command.arg("--release");
        }
        command.arg("--prefix");
        if staged {
            command.env("DESTDIR", &p.dir).arg("/");
        } else {
            command.env_remove("DESTDIR").arg(&p.dir);
        }
        let out = command.output().unwrap();
        assert!(
            out.status.success(),
            "{action}: {:?} {}",
            out.status,
            text(&out)
        );
        assert_eq!(p.exists("bin/demo"), action == "install");
    }
}

#[test]
fn an_explicit_prefix_supports_managed_uninstall() {
    let project = Project::temporary("install-prefix");
    project.write("src/bin/demo.cpp", "int main() { return 0; }\n");
    let prefix = project.dir.join("prefix");
    let mut command = Command::new(easypp());
    command.current_dir(&project.dir).env_remove("DESTDIR");
    let installed = command
        .args(["install", "--release", "--prefix"])
        .arg(&prefix)
        .output()
        .unwrap();
    assert!(installed.status.success(), "{}", text(&installed));
    assert!(prefix.join("bin/demo").exists());

    let uninstall = || {
        let mut command = Command::new(easypp());
        command
            .current_dir(&project.dir)
            .env_remove("DESTDIR")
            .env("PATH", "")
            .args(["uninstall", "--prefix"])
            .arg(&prefix);
        command
    };
    let rejected = uninstall().arg("--release").output().unwrap();
    assert!(!rejected.status.success());
    assert!(text(&rejected).contains("--release does not apply"));
    assert!(prefix.join("bin/demo").exists());
    let rejected = uninstall()
        .env("DESTDIR", project.dir.join("staging"))
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(text(&rejected).contains("DESTDIR"), "{}", text(&rejected));
    let rejected = uninstall()
        .args(["--target", "aarch64-linux-gnu"])
        .output()
        .unwrap();
    assert!(!rejected.status.success());
    assert!(
        text(&rejected).contains("staged cross-target"),
        "{}",
        text(&rejected)
    );
    assert!(prefix.join("bin/demo").exists());

    let removed = uninstall().output().unwrap();
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(!prefix.join("bin/demo").exists());
}

#[test]
fn git_urls_install_upgrade_and_uninstall_without_a_checkout() {
    let project = Project::temporary("install-git");
    // The caller's project and .env belong to another build.
    project
        .write("src/bin/caller.c", "int main(void) { return 0; }\n")
        .write(".env", "CC=/nonexistent/cc\n")
        .write("../repo/src/bin/old.c", "int main(void) { return 0; }\n")
        .write("../repo/src/libs/answer/answer.hpp", "int answer();\n")
        .write("../plain/README.md", "Not a project\n");
    let parent = project.dir.parent().unwrap();
    let repo = |name: &str| {
        let dir = parent.join(name);
        git_in(&dir, &["init", "-q"]);
        git_in(&dir, &["add", "."]);
        git_in(&dir, &["commit", "-qm", "first"]);
        format!("file://{}", dir.display())
    };
    let url = repo("repo");
    let git = |args: &[&str]| git_in(&parent.join("repo"), args);
    let pin = git(&["rev-parse", "HEAD"]);
    git(&["mv", "src/bin/old.c", "src/bin/new.c"]);
    git(&["commit", "-qm", "rename"]);
    // A clone below the caller's project must not fall back to it.
    let tmp = project.dir.join("tmp");
    fs::create_dir(&tmp).unwrap();
    let prefix = project.dir.join("prefix");
    let run = |args: &[&str]| {
        let out = Command::new(easypp())
            .current_dir(&project.dir)
            .env_remove("DESTDIR")
            .env("TMPDIR", &tmp)
            .args(args)
            .arg("--prefix")
            .arg(&prefix)
            .output()
            .unwrap();
        assert_eq!(fs::read_dir(&tmp).unwrap().count(), 0, "{}", text(&out));
        out
    };

    let installed = run(&["install", &url, "--rev", &pin, "--release"]);
    assert!(installed.status.success(), "{}", text(&installed));
    assert!(prefix.join("bin/old").is_file());
    assert!(prefix.join("lib/cmake/repo/repoConfig.cmake").is_file());
    let upgraded = run(&["install", &url, "--release", "--override"]);
    assert!(upgraded.status.success(), "{}", text(&upgraded));
    assert!(prefix.join("bin/new").is_file());
    assert!(!prefix.join("bin/old").exists());

    let rejected = run(&["install", &repo("plain"), "--release"]);
    assert!(!rejected.status.success());
    assert!(text(&rejected).contains("no project found"));
    assert!(!prefix.join("bin/caller").exists());

    let removed = run(&["uninstall", &url]);
    assert!(removed.status.success(), "{}", text(&removed));
    assert!(!prefix.join("bin/new").exists());
    assert!(!prefix.join("include/answer/answer.hpp").exists());
}

#[test]
fn rejects_staging_destinations_that_escape_the_root() {
    let project = Project::temporary("stage-paths");
    project.write("src/bin/demo.cpp", "int main() { return 0; }\n");
    let stage = project.dir.join("stage");
    let outside = project.dir.join("outside");
    fs::create_dir(&stage).unwrap();
    fs::create_dir(&outside).unwrap();
    symlink(&outside, stage.join("usr")).unwrap();
    let command = |prefix| {
        Command::new(easypp())
            .current_dir(&project.dir)
            .env("DESTDIR", &stage)
            .args(["install", "--prefix", prefix])
            .output()
            .unwrap()
    };
    let traversal = command("/usr/../outside");
    assert!(!traversal.status.success());
    assert!(text(&traversal).contains("--prefix must be an absolute path"));
    let redirected = command("/usr/local");
    assert!(!redirected.status.success());
    assert!(text(&redirected).contains("cannot recover installation"));

    let linked_root = project.dir.join("linked-root");
    symlink(&outside, &linked_root).unwrap();
    let redirected_root = Command::new(easypp())
        .current_dir(&project.dir)
        .env("DESTDIR", linked_root.join("."))
        .args(["install", "--prefix", "/usr"])
        .output()
        .unwrap();
    assert!(!redirected_root.status.success());
    assert!(text(&redirected_root).contains("cannot recover installation"));
    assert!(!project.exists("build"));
    assert_eq!(fs::read_dir(outside).unwrap().count(), 0);
}

#[test]
fn visibility_keeps_private_flags_out_of_native_and_installed_clients() {
    if !["cmake", "ninja", "pkg-config", "ar"].into_iter().all(have) {
        return;
    }
    let p = Project::temporary("visibility");
    let client = r#"#include <api/api.h>
#if defined(INTERNAL_SDK) || defined(api_EXPORTS) || defined(engine_EXPORTS)
#error private definition leaked
#endif
#if __has_include(<internalsdk/value.h>)
#error private include directory leaked
#endif
int main(void) { return answer() != 42; }
"#;
    p.write("src/libs/api/api.h", "#include \"types.h\"\nint answer(void);\n")
        .write("src/libs/api/types.h", "#include <publicsdk/value.h>\n#ifndef PUBLIC_SDK\n#error missing public definition\n#endif\n")
        .write("src/libs/api/private/detail.h", "#include <engine/engine.h>\n")
        .write("src/libs/api/api.c", "#include \"api.h\"\n#include \"private/detail.h\"\n#include <publicsdk/value.h>\nint answer(void) { return engine(); }\n")
        .write("src/libs/engine/engine.h", "int engine(void);\n")
        .write("src/libs/engine/engine.c", "#include <internalsdk/value.h>\nint engine(void) { return sdk() + INTERNAL_SDK; }\n")
        .write("src/bin/client.c", client)
        .write("consumer/main.c", client)
        .write("consumer/CMakeLists.txt", "cmake_minimum_required(VERSION 3.25)\nproject(client C)\nfind_package(p CONFIG REQUIRED)\nadd_executable(client main.c)\ntarget_link_libraries(client PRIVATE p::api)\n")
        .write("external/publicsdk/value.h", "")
        .write("internal/internalsdk/value.h", "int sdk(void);\n")
        .write("internal/sdk.c", "int sdk(void) { return 41; }\n")
        .write("pc/publicsdk.pc", "Name: publicsdk\nDescription: public\nVersion: 1\nCflags: -I${pcfiledir}/../external -DPUBLIC_SDK\n")
        .write("pc/internalsdk.pc", "Name: internalsdk\nDescription: internal\nVersion: 1\nCflags: -I${pcfiledir}/../internal -DINTERNAL_SDK=1\nLibs: -L${pcfiledir}/../internal -lsdk\n");
    let run = |program: &Path, args: &[&str], prefix: &str| {
        let out = Command::new(program)
            .args(args)
            .current_dir(&p.dir)
            .env(
                "PKG_CONFIG_PATH",
                format!(
                    "{}/{prefix}/lib/pkgconfig:{}/pc",
                    p.dir.display(),
                    p.dir.display()
                ),
            )
            .env_remove("LD_LIBRARY_PATH")
            .env_remove("DESTDIR")
            .output()
            .unwrap();
        assert!(out.status.success(), "{program:?} {args:?}: {}", text(&out));
        text(&out)
    };
    run(
        Path::new("clang"),
        &["-fPIC", "-c", "internal/sdk.c", "-o", "sdk.o"],
        "",
    );
    run(Path::new("ar"), &["rcs", "internal/libsdk.a", "sdk.o"], "");
    let explanation = run(Path::new(easypp()), &["info", "--explain"], "");
    assert!(
        explanation.contains("api: private engine")
            && explanation.contains("api: public publicsdk"),
        "{explanation}"
    );
    for linkage in ["static", "shared"] {
        let native = format!("native-{linkage}");
        let exported = format!("exported-{linkage}");
        let build = format!("cmake-{linkage}");
        run(
            Path::new(easypp()),
            &[
                "install",
                "--release",
                "--linkage",
                linkage,
                "--prefix",
                p.dir.join(&native).to_str().unwrap(),
            ],
            "",
        );
        run(
            Path::new(easypp()),
            &["export-cmake", "--force", "--linkage", linkage],
            "",
        );
        let cmake = Path::new("cmake");
        run(
            cmake,
            &[
                "-S",
                ".",
                "-B",
                &build,
                "-G",
                "Ninja",
                "-DCMAKE_BUILD_TYPE=Release",
                "-DCMAKE_INSTALL_LIBDIR=lib",
                &format!("-DCMAKE_INSTALL_PREFIX={}", p.dir.join(&exported).display()),
            ],
            "",
        );
        run(cmake, &["--build", &build, "--target", "install"], "");
        for prefix in [&native, &exported] {
            assert!(!p.exists(&format!("{prefix}/include/api/private/detail.h")));
            run(Path::new(&format!("./{prefix}/bin/client")), &[], prefix);
            let dir = format!("consumer-{prefix}");
            run(
                cmake,
                &[
                    "-S",
                    "consumer",
                    "-B",
                    &dir,
                    "-G",
                    "Ninja",
                    &format!("-DCMAKE_PREFIX_PATH={}", p.dir.join(prefix).display()),
                ],
                prefix,
            );
            run(cmake, &["--build", &dir], prefix);
            run(Path::new(&format!("./{dir}/client")), &[], prefix);
            for mode in ["", "--static"] {
                run(
                    Path::new("sh"),
                    &[
                        "-ec",
                        &format!(
                            "clang consumer/main.c $(pkg-config {mode} --cflags --libs api) -o pc-client && LD_LIBRARY_PATH={prefix}/lib ./pc-client"
                        ),
                    ],
                    prefix,
                );
            }
        }
    }
}

#[test]
fn native_and_cmake_installs_omit_excluded_headers() {
    let p = Project::temporary("install-exclude");
    p.write(
        "easypp.conf",
        r#"exclude = ["src/libs/**/examples", "src/libs/api/omit *.hpp", "src/thirdparty/vendor/include/vendor/omit.hpp"]"#,
    )
    .write("src/libs/api/public.hpp", "#include <vendor/real.hpp>\n")
    .write("src/libs/api/examples/nested/demo.h", "#pragma once\n")
    .write("src/libs/api/omit me.hpp", "#pragma once\n")
    .write("src/thirdparty/vendor/include/vendor/real.hpp", "#pragma once\n")
    .write("src/thirdparty/vendor/include/vendor/omit.hpp", "#pragma once\n");
    let native = p.dir.join("native");
    let output = Command::new(easypp())
        .current_dir(&p.dir)
        .env_remove("DESTDIR")
        .args(["install", "--prefix"])
        .arg(&native)
        .output()
        .unwrap();
    assert!(output.status.success(), "{}", text(&output));
    p.ok(&["export-cmake"]);
    run_cmake(&p.dir, &["-S", ".", "-B", "out", "-G", "Ninja"]);
    run_cmake(&p.dir, &["--install", "out", "--prefix", "exported"]);
    for prefix in [native, p.dir.join("exported")] {
        let include = prefix.join("include");
        assert!(include.join("api/public.hpp").is_file());
        assert!(
            include
                .join("easypp/thirdparty/vendor/vendor/real.hpp")
                .is_file()
        );
        for path in [
            "api/examples",
            "api/omit me.hpp",
            "easypp/thirdparty/vendor/vendor/omit.hpp",
        ] {
            assert!(
                !include.join(path).exists(),
                "{}",
                include.join(path).display()
            );
        }
    }
}

#[test]
fn public_headers_cannot_require_excluded_headers() {
    let p = Project::temporary("excluded-api");
    p.write("src/libs/api/detail.hpp", "int detail();\n")
        .write(
            "src/libs/api/api.cpp",
            "#include \"api.hpp\"\n#include \"detail.hpp\"\nint detail() { return 42; }\n",
        )
        .write("src/libs/api/api.hpp", "#include \"detail.hpp\"\n");
    p.ok(&["info"]);
    p.write("easypp.conf", r#"exclude = ["src/libs/api/detail.hpp"]"#);
    for public in [
        "#include \"detail.hpp\"\n",
        "#define DETAIL \"detail.hpp\"\n#include DETAIL\n",
    ] {
        p.write("src/libs/api/api.hpp", public);
        let error = p.fails(&["info"]);
        assert!(
            error.contains("api.hpp includes excluded header") && error.contains("detail.hpp"),
            "{error}"
        );
    }
    p.write(
        "src/libs/api/api.hpp",
        "#ifdef api_EXPORTS\n#include \"detail.hpp\"\n#endif\n",
    );
    p.ok(&["build", "--linkage", "shared"]);
    p.write("src/libs/other/detail.hpp", "#include \"nested.hpp\"\n")
        .write("src/libs/other/nested.hpp", "#define OTHER 42\n")
        .write(
            "src/libs/api/api.hpp",
            "#ifdef api_EXPORTS\n#include <other/detail.hpp>\n#endif\n",
        )
        .write(
            "src/libs/api/api.cpp",
            "#include \"api.hpp\"\nint answer() { return OTHER; }\n",
        )
        .write("easypp.conf", r#"exclude = ["src/libs/other"]"#);
    p.ok(&["build", "--linkage", "shared"]);
    p.write("src/libs/api/api.hpp", "#include <other/detail.hpp>\n");
    let error = p.fails(&["export-cmake"]);
    assert!(
        error.contains("api.hpp includes excluded header") && error.contains("other/detail.hpp"),
        "{error}"
    );
}

#[test]
fn visibility_rejects_an_uninstallable_public_header() {
    let p = Project::temporary("private-header");
    p.write("src/libs/api/api.hpp", "#include \"private/detail.hpp\"\n")
        .write("src/libs/api/private/detail.hpp", "int value();\n");
    let error = p.fails(&["info"]);
    assert!(
        error.contains("api.hpp includes private header") && error.contains("private/detail.hpp"),
        "{error}"
    );
}
