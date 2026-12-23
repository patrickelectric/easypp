use super::support::*;

fn demo(test: &str) -> Project {
    let project = Project::temporary(test);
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
        .write("data/demo.desktop", "[Desktop Entry]\nName=Demo\n")
        .write("easypp.conf", "version = \"1.2.3\"\n");
    project
}

fn listing(dir: &Path, args: &[&str]) -> String {
    let out = Command::new(args[0])
        .args(&args[1..])
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "{} {args:?}: {}",
        dir.display(),
        text(&out)
    );
    text(&out)
}

/// File names from tar, unzip or dpkg-deb listings.
fn names(listing: &str) -> Vec<String> {
    listing
        .lines()
        .map(|line| {
            let name = if line.starts_with(['-', 'd', 'l']) && line.contains(' ') {
                line.split_whitespace().last().unwrap_or(line)
            } else {
                line
            };
            name.trim_start_matches("./").to_string()
        })
        .collect()
}

fn check_installed(listing: &str) {
    let names = names(listing);
    for expected in [
        "usr/",
        "usr/bin/demo",
        "usr/include/answer/answer.hpp",
        "usr/include/answer/detail/offset.inl",
        "usr/lib/cmake/p/pConfig.cmake",
        "usr/lib/libanswer.so",
        "usr/lib/pkgconfig/answer.pc",
        "usr/share/applications/demo.desktop",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "missing {expected} in {listing}"
        );
    }
}

fn check_checksum(package: &Path) {
    let sidecar = PathBuf::from(format!("{}.sha256", package.display()));
    let name = package.file_name().unwrap().to_string_lossy();
    let sum = listing(package.parent().unwrap(), &["sha256sum", &name]);
    let digest = sum.split_whitespace().next().unwrap();
    assert_eq!(
        fs::read_to_string(&sidecar).unwrap(),
        format!("{digest}  {name}\n")
    );
}

/// Read the members of a Debian ar archive.
fn ar_members(deb: &[u8]) -> Vec<(String, Vec<u8>)> {
    assert_eq!(&deb[..8], b"!<arch>\n");
    let mut members = Vec::new();
    let mut offset = 8;
    while offset < deb.len() {
        let header = &deb[offset..offset + 60];
        assert_eq!(&header[58..], b"\x60\n");
        let name = String::from_utf8_lossy(&header[..16]).trim().to_string();
        let size: usize = String::from_utf8_lossy(&header[48..58])
            .trim()
            .parse()
            .unwrap();
        let start = offset + 60;
        members.push((name, deb[start..start + size].to_vec()));
        offset = start + size + size % 2;
    }
    members
}

#[test]
fn packages_the_staged_installation_with_checksums() {
    let project = demo("package");
    project.ok(&[
        "package",
        "--format",
        "tar.zst",
        "--format",
        "zip",
        "--format",
        "deb",
        "--format",
        "deb",
        "--release",
        "--linkage",
        "shared",
    ]);
    let output = project.dir.join("build/packages");
    let mut written: Vec<_> = fs::read_dir(&output)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    written.sort();
    assert_eq!(
        written,
        [
            "p-1.2.3.tar.zst",
            "p-1.2.3.tar.zst.sha256",
            "p-1.2.3.zip",
            "p-1.2.3.zip.sha256",
            "p_1.2.3_amd64.deb",
            "p_1.2.3_amd64.deb.sha256",
        ]
    );
    for name in ["p-1.2.3.tar.zst", "p-1.2.3.zip", "p_1.2.3_amd64.deb"] {
        check_checksum(&output.join(name));
    }

    let tar = listing(&output, &["tar", "--zstd", "-tvf", "p-1.2.3.tar.zst"]);
    check_installed(&tar);
    assert!(tar.contains("-rwxr-xr-x"), "{tar}");
    let extracted = project.dir.join("extracted");
    fs::create_dir(&extracted).unwrap();
    listing(
        &extracted,
        &[
            "tar",
            "--zstd",
            "-xf",
            output.join("p-1.2.3.tar.zst").to_str().unwrap(),
        ],
    );
    assert!(
        Command::new(extracted.join("usr/bin/demo"))
            .status()
            .unwrap()
            .success()
    );

    if have("unzip") {
        check_installed(&listing(&output, &["unzip", "-Z1", "p-1.2.3.zip"]));
        let modes = listing(&output, &["unzip", "-Z", "p-1.2.3.zip"]);
        assert!(
            modes
                .lines()
                .any(|line| line.starts_with("-rwxr-xr-x") && line.ends_with("usr/bin/demo")),
            "{modes}"
        );
    }

    let deb = fs::read(output.join("p_1.2.3_amd64.deb")).unwrap();
    let members = ar_members(&deb);
    assert_eq!(
        members
            .iter()
            .map(|(name, _)| name.as_str())
            .collect::<Vec<_>>(),
        ["debian-binary", "control.tar.zst", "data.tar.zst"]
    );
    assert_eq!(members[0].1, b"2.0\n");
    fs::write(project.dir.join("control.tar.zst"), &members[1].1).unwrap();
    fs::write(project.dir.join("data.tar.zst"), &members[2].1).unwrap();
    let control = listing(
        &project.dir,
        &["tar", "--zstd", "-xOf", "control.tar.zst", "control"],
    );
    for field in [
        "Package: p\n",
        "Version: 1.2.3\n",
        "Architecture: amd64\n",
        "Maintainer: p <p@localhost>\n",
        "Description: p packaged by easypp\n",
    ] {
        assert!(control.contains(field), "missing {field:?} in {control}");
    }
    let data = listing(&project.dir, &["tar", "--zstd", "-tvf", "data.tar.zst"]);
    check_installed(&data);
    assert!(data.lines().all(|line| line.contains(" 0/0 ")), "{data}");

    if have("dpkg-deb") {
        let info = listing(&output, &["dpkg-deb", "-I", "p_1.2.3_amd64.deb"]);
        assert!(info.contains("Package: p"), "{info}");
        check_installed(&listing(&output, &["dpkg-deb", "-c", "p_1.2.3_amd64.deb"]));
    }
}

#[test]
fn defaults_to_a_tar_zst_and_honors_prefix_and_output_dir() {
    let project = demo("package-defaults");
    let help = project.ok(&["package", "--help"]);
    for flag in [
        "--format",
        "--output-dir",
        "--prefix",
        "--linkage",
        "--release",
    ] {
        assert!(help.contains(flag), "missing {flag} in {help}");
    }
    project.ok(&["package", "--release"]);
    assert!(project.exists("build/packages/p-1.2.3.tar.zst"));
    assert!(project.exists("build/packages/p-1.2.3.tar.zst.sha256"));
    assert!(!project.exists("build/packages/p-1.2.3.zip"));

    project.ok(&[
        "package",
        "--release",
        "--prefix",
        "/opt/demo",
        "--output-dir",
        "dist",
    ]);
    let tar = listing(
        &project.dir.join("dist"),
        &["tar", "--zstd", "-tf", "p-1.2.3.tar.zst"],
    );
    assert!(
        names(&tar).iter().any(|name| name == "opt/demo/bin/demo"),
        "{tar}"
    );

    let rejected = project.fails(&["package", "--release", "--format", "rpm"]);
    assert!(rejected.contains("rpm"), "{rejected}");
    let rejected = project.fails(&["package", "--release", "--prefix", "usr"]);
    assert!(
        rejected.contains("--prefix must be an absolute path"),
        "{rejected}"
    );
}
