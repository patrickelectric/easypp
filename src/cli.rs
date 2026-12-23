use clap::{
    Args, CommandFactory, FromArgMatches, Parser, Subcommand, error::ErrorKind, value_parser,
};
use easypp_core::{cross, layout::NameFilter, options::Options};
use std::ffi::OsString;
use std::num::NonZeroUsize;
use std::path::PathBuf;

#[derive(Parser)]
#[command(
    version,
    defer(scope_options),
    infer_subcommands = true,
    about = "Build, run, and test C and C++ projects from their folder layout",
    after_help = "Start here:\n  easypp new hello\n  cd hello\n  easypp run\n\nSee `easypp build --help` for build and target options. Find more help with `easypp help <command>` or `easypp help deps add`."
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Actions,
    #[command(flatten)]
    pub build: BuildArgs,
    /// Load additional environment assignments from a file.
    #[arg(long, global = true, value_name = "FILE")]
    pub env: Option<PathBuf>,
}

// Clap propagates global arguments before it builds each subcommand. Keep
// their placement flexible, but only offer applicable options at each level.
fn scope_options(cmd: clap::Command) -> clap::Command {
    let name = cmd.get_name().to_owned();
    let cmd = cmd.mut_subcommands(|sub| match name.as_str() {
        "jobs" if sub.get_name() != "submit" => sub.defer(|cmd| scope_flags(cmd, "jobs")),
        // The two install commands have different option sets.
        "deps" => sub.defer(|cmd| scope_flags(cmd, "deps")),
        _ => sub.defer(scope_options),
    });
    scope_flags(cmd, &name)
}

fn scope_flags(cmd: clap::Command, name: &str) -> clap::Command {
    // Clap merges global values across subcommands. A local group preserves
    // which options were actually supplied at each level before that merge.
    let flags = clap::ArgGroup::new("global_flags").multiple(true).args(
        cmd.get_arguments()
            .filter(|arg| arg.is_global_set())
            .map(|arg| arg.get_id().clone()),
    );
    let group = cmd.has_subcommands();
    cmd.group(flags).mut_args(|arg| {
        if !arg.is_global_set() {
            return arg;
        }
        let flag = arg.get_id().as_str();
        let visible = match name {
            "easypp" => matches!(flag, "release" | "jobs" | "verbose" | "environment"),
            "new" | "jobs" => false,
            _ if group => false,
            "uninstall" | "fmt" | "doc" => flag == "env",
            "info" | "lint" | "export-cmake" | "watch" if flag == "no_provision" => false,
            "clean" if flag == "linkage" => {
                return arg
                    .hide(false)
                    .help("Limit cleanup to the selected library linkage");
            }
            "clean" => matches!(flag, "env" | "environment" | "target" | "sysroot"),
            "cuda-arch" => matches!(flag, "env" | "environment" | "verbose" | "no_cache"),
            _ => {
                let visible = match flag {
                    "no_cache" | "no_sanitize" | "no_provision" | "linkage" => name != "deps",
                    "board" => matches!(name, "build" | "run" | "info"),
                    "kernel_build" => matches!(name, "build" | "test" | "info"),
                    "target" | "sysroot" => !matches!(name, "debug" | "export-cmake" | "submit"),
                    _ => true,
                };
                let heading = match flag {
                    "target" | "sysroot" | "kernel_build" | "board" => "Targets",
                    "environment" | "env" | "no_provision" => "Environment",
                    _ => "Build options",
                };
                let arg = match (name, flag) {
                    ("info", "jobs") => {
                        arg.help("Limit parallel compiler probes during dependency discovery")
                    }
                    ("info", "board") => {
                        arg.help("Inspect one board and check its build tools and runner")
                    }
                    ("info", "kernel_build") => arg.help(
                        "Check the configured Linux kernel tree for --target (implies --check)",
                    ),
                    _ => arg,
                };
                return arg.hide(!visible).help_heading(heading);
            }
        };
        arg.hide(!visible)
    })
}

// Static completion generators can include hidden globals. Project the built
// parser into local, visible options so Clap cannot propagate them a second time.
fn visible_command(cmd: &clap::Command) -> clap::Command {
    let mut visible = clap::Command::new(cmd.get_name().to_owned());
    if let Some(about) = cmd.get_about() {
        visible = visible.about(about.clone());
    }
    if let Some(version) = cmd.get_version() {
        visible = visible.version(version.to_owned());
    }
    let args = cmd
        .get_arguments()
        .filter(|arg| !arg.is_hide_set() && !matches!(arg.get_id().as_str(), "help" | "version"))
        .filter(|arg| cmd.get_name() != "completions" || !arg.is_global_set())
        .cloned()
        .map(|arg| arg.global(false));
    visible.args(args).subcommands(
        cmd.get_subcommands()
            .filter(|sub| !sub.is_hide_set() && sub.get_name() != "help")
            .map(visible_command),
    )
}

impl Cli {
    pub fn completions(
        shell: clap_complete::Shell,
        out: &mut dyn std::io::Write,
    ) -> std::io::Result<()> {
        use clap_complete::Generator;
        let mut parser = Self::command();
        parser.build();
        let mut command = visible_command(&parser).bin_name("easypp");
        command.build();
        shell.try_generate(&command, out)?;
        out.flush()
    }

    pub fn read(args: impl Iterator<Item = OsString>) -> Self {
        let mut cmd = Self::command();
        let matches = cmd
            .try_get_matches_from_mut(args)
            .unwrap_or_else(|e| e.exit());
        let (mut current, mut selected) = (&cmd, &matches);
        let mut seen = std::collections::HashSet::new();
        loop {
            if let Some(mut flags) = selected.get_many::<clap::Id>("global_flags")
                && let Some(id) = flags.find(|id| !seen.insert(*id))
            {
                let arg = current
                    .get_arguments()
                    .find(|arg| arg.get_id() == id)
                    .unwrap();
                current
                    .clone()
                    .error(
                        ErrorKind::ArgumentConflict,
                        format!("the argument '{arg}' cannot be used multiple times"),
                    )
                    .exit();
            }
            let Some((name, child)) = selected.subcommand() else {
                break;
            };
            current = current.find_subcommand(name).unwrap();
            selected = child;
        }
        let mut cli = Self::from_arg_matches(&matches).unwrap_or_else(|e| e.exit());
        if let Err(error) = cli.build.validate_targets() {
            error.exit();
        }
        let (command, unused): (&str, &[&str]) = match &cli.command {
            Actions::Test(args) if args.list => (
                "easypp test --list",
                &["jobs", "no_sanitize", "no_provision"],
            ),
            Actions::Info { .. } if cli.build.board.is_some() => (
                "easypp info --board",
                &[
                    "jobs",
                    "release",
                    "linkage",
                    "no_cache",
                    "no_sanitize",
                    "explain",
                ],
            ),
            _ => (current.get_bin_name().unwrap_or(current.get_name()), &[]),
        };
        if let Some(arg) = current.get_arguments().find(|arg| {
            let id = arg.get_id().as_str();
            ((arg.is_global_set() && arg.is_hide_set()) || unused.contains(&id))
                && selected.value_source(id) == Some(clap::parser::ValueSource::CommandLine)
        }) {
            let flag = arg.get_long().unwrap();
            let message = match (current.get_name(), flag) {
                ("install" | "add", "no-provision") => "The deps command installs packages and cannot be used with --no-provision.".into(),
                ("uninstall", "target") => "Use your packaging tool to remove staged cross-target files.".into(),
                ("debug", "target") => "Cross-target debugging needs QEMU's remote debugger. Use easypp run or test with this target.".into(),
                ("export-cmake", "target") => "CMake export for cross targets requires a target toolchain file. Build this target with easypp.".into(),
                _ => format!("--{flag} does not apply to {command}"),
            };
            current
                .clone()
                .error(ErrorKind::ArgumentConflict, message)
                .exit();
        }
        // Resolve the test mode after global options on both sides of
        // the command have been merged, before opening any output files.
        if let Actions::Test(args) = &mut cli.command {
            if cli.build.kernel_build.is_some() {
                if args.backend.is_some()
                    || args.filter.is_some()
                    || args.list
                    || args.environment.report
                    || args.environment.frozen.is_some()
                    || args.results.is_some()
                    || !args.args.is_empty()
                {
                    current.clone().error(ErrorKind::ArgumentConflict,
                        "--kernel-build selects a QEMU module test. Use --program and --timeout to configure the guest.").exit();
                }
                cli.command = Actions::KernelTest {
                    program: args.program.take(),
                    #[cfg(target_os = "linux")]
                    timeout: args.timeout.unwrap_or(120),
                };
            } else if args.program.is_some() {
                current
                    .clone()
                    .error(
                        ErrorKind::MissingRequiredArgument,
                        "--program requires --kernel-build DIR",
                    )
                    .exit();
            }
        }
        cli
    }
}

#[derive(Args)]
pub struct BuildArgs {
    /// Select a named project environment or use local for the defaults.
    #[arg(long, global = true, value_name = "NAME")]
    pub environment: Option<String>,
    /// Select the optimized Release profile. Debug is the default.
    #[arg(short, long, global = true)]
    release: bool,
    /// Set the number of parallel build and test jobs (default: available CPUs).
    #[arg(short, long, global = true, value_name = "N")]
    pub(crate) jobs: Option<NonZeroUsize>,
    /// Print compiler and linker commands.
    #[arg(short, long, global = true)]
    verbose: bool,
    /// Ignore the discovery cache for this invocation.
    #[arg(long, global = true)]
    no_cache: bool,
    /// Use installed packages and modules only.
    #[arg(long, global = true)]
    pub(crate) no_provision: bool,
    /// Disable AddressSanitizer and UBSan in Debug builds.
    #[arg(long, global = true)]
    no_sanitize: bool,
    /// Build static archives (default) or shared libraries.
    #[arg(long, global = true, value_enum)]
    pub linkage: Option<Linkage>,
    /// Cross-compile for a target triple such as aarch64-linux-gnu.
    #[arg(long, global = true, value_name = "TRIPLE")]
    pub(crate) target: Option<String>,
    /// Override the automatically detected target SDK and QEMU runtime root.
    #[arg(long, global = true, value_name = "DIR")]
    sysroot: Option<PathBuf>,
    /// Configured build tree for the target Linux kernel.
    #[arg(long, global = true, value_name = "DIR")]
    kernel_build: Option<PathBuf>,
    /// Select a built-in or project firmware board.
    #[arg(long, global = true, value_name = "BOARD")]
    board: Option<String>,
}

impl BuildArgs {
    // Clap checks argument relationships separately on each side of the
    // subcommand. Validate global flags once their values have been merged.
    fn validate_targets(&self) -> Result<(), clap::Error> {
        if self.target.is_none() {
            for (name, value) in [
                ("--sysroot", &self.sysroot),
                ("--kernel-build", &self.kernel_build),
            ] {
                if value.is_some() {
                    return Err(Cli::command().error(
                        ErrorKind::MissingRequiredArgument,
                        format!("{name} requires --target <TRIPLE>"),
                    ));
                }
            }
        }
        if self.board.is_some() && self.target.is_some() {
            return Err(Cli::command().error(
                ErrorKind::ArgumentConflict,
                "--board cannot be used with --target",
            ));
        }
        Ok(())
    }
}

#[derive(Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum PackageFormat {
    #[value(name = "tar.zst")]
    TarZst,
    Zip,
    Deb,
}

#[derive(Clone, Copy, clap::ValueEnum)]
pub enum Linkage {
    Static,
    Shared,
}

#[cfg(target_os = "linux")]
impl BuildArgs {
    // Reconstruct from parsed values so flags before the subcommand and
    // arguments containing "submit" or "--" survive the batch boundary.
    pub fn submission(
        self,
        backend: Option<Backend>,
        array: Option<String>,
        program: ProgramArgs,
        env_file: Option<PathBuf>,
    ) -> easypp_experiments::Submission {
        use easypp_experiments::{Backend as Runner, Submission};
        let mut args = Vec::<OsString>::new();
        for (enabled, flag) in [
            (self.release, "--release"),
            (self.verbose, "--verbose"),
            (self.no_cache, "--no-cache"),
            (self.no_provision, "--no-provision"),
            (self.no_sanitize, "--no-sanitize"),
        ] {
            if enabled {
                args.push(flag.into());
            }
        }
        if let Some(jobs) = self.jobs {
            args.extend(["--jobs".into(), jobs.to_string().into()]);
        }
        if matches!(self.linkage, Some(Linkage::Shared)) {
            args.extend(["--linkage".into(), "shared".into()]);
        }
        args.extend(program.name.iter().map(OsString::from));
        args.push("--".into());
        args.extend(program.args);
        Submission {
            environment: self.environment,
            backend: match backend {
                None => Runner::Auto,
                Some(Backend::Local) => Runner::Local,
                Some(Backend::Slurm) => Runner::Slurm,
            },
            array,
            target: program.name,
            jobs: self.jobs,
            provision: !self.no_provision,
            args,
            env_file,
        }
    }
}

impl TryFrom<BuildArgs> for Options {
    type Error = String;

    fn try_from(args: BuildArgs) -> Result<Self, String> {
        let mut options = Self::default();
        options.cross = args
            .target
            .map(|triple| cross::Target::new(triple, args.sysroot, args.kernel_build.is_some()))
            .transpose()?;
        options.release = args.release;
        if let Some(jobs) = args.jobs {
            options.jobs = jobs.get();
        }
        #[cfg(target_os = "linux")]
        easypp_hpc::slurm::limit_jobs(&mut options.jobs, args.jobs.is_some());
        options.verbose = args.verbose;
        options.cache &= !args.no_cache;
        options.provision = !args.no_provision;
        options.sanitize &= !args.no_sanitize;
        options.shared = matches!(args.linkage, Some(Linkage::Shared));
        options.board = args.board;
        options.kernel_build = args
            .kernel_build
            .map(|path| {
                path.canonicalize()
                    .map_err(|e| format!("cannot open kernel build tree {}: {e}", path.display()))
            })
            .transpose()?;
        Ok(options)
    }
}

/// Internal arguments for the short-lived module discovery process.
#[cfg(target_os = "linux")]
#[derive(Parser)]
#[command(no_binary_name = true, disable_help_flag = true)]
pub struct HpcProbe {
    #[arg(long)]
    pub managed: bool,
    #[arg(long)]
    pub environment: Option<String>,
    #[arg(long)]
    pub release: bool,
    #[arg(long)]
    pub no_cache: bool,
    #[arg(long)]
    pub link: bool,
    #[arg(long)]
    pub diagnose: Option<String>,
    pub headers: Vec<String>,
}

#[derive(Subcommand)]
pub enum Actions {
    /// Create a project in a new directory or use . for the current directory.
    #[command(
        after_help = "Examples\n  easypp new hello\n  easypp new .\n  easypp new --list\n  easypp new --example desktop/qt/qt-tasks my-app"
    )]
    New {
        /// Directory to create. Defaults to the example's project name.
        #[arg(value_name = "DIR", required_unless_present_any = ["list", "example"])]
        name: Option<String>,
        /// Fetch a project from the example catalog.
        #[arg(long, value_name = "TYPE/LIBRARY/PROJECT")]
        example: Option<String>,
        /// List available examples without creating a project.
        #[arg(long, conflicts_with_all = ["name", "example"])]
        list: bool,
    },
    /// Compile the project's libraries and executables.
    #[command(
        after_help = "Example: easypp build --release -j4\n\nMissing or stale managed dependencies are installed automatically except with --no-provision or --frozen."
    )]
    Build {
        #[command(flatten)]
        environment: ReportArgs,
        /// Explain why each stale output needs rebuilding.
        #[arg(long)]
        explain: bool,
        /// Build project libraries.
        #[arg(long)]
        libs: bool,
        /// Build program executables.
        #[arg(long)]
        binaries: bool,
        /// Build test executables without running them.
        #[arg(long = "tests")]
        test: bool,
    },
    /// Build and run an executable from src/bin.
    #[command(after_help = "Example: easypp run hello -- --greeting Alice")]
    Run {
        /// Select the execution backend. Defaults to local outside Slurm unless the project requests it.
        #[cfg(target_os = "linux")]
        #[arg(long)]
        backend: Option<Backend>,
        #[command(flatten)]
        program: ProgramArgs,
    },
    /// Run tests from src/tests or boot kernel modules in QEMU.
    #[command(
        after_help = "Examples\n  easypp test zipjson -- --gtest_filter=ZipJson.*\n  easypp test --target aarch64-linux-gnu --kernel-build DIR --program roll"
    )]
    Test(TestArgs),
    #[command(skip)]
    KernelTest {
        program: Option<String>,
        #[cfg(target_os = "linux")]
        timeout: u64,
    },
    /// Build and debug a program or test with LLDB or GDB.
    #[command(after_help = "Example: easypp debug hello")]
    Debug(ProgramArgs),
    /// Show the environment, targets and dependencies, or check the toolchain.
    Info {
        /// Check the toolchain and dependencies. Also works outside a project.
        #[arg(long)]
        check: bool,
        /// Run checks and explain dependency visibility and external header providers.
        #[arg(long)]
        explain: bool,
    },
    /// Manage project dependencies.
    #[command(
        infer_subcommands = true,
        after_help = "Find more help with `easypp help deps add` or `easypp help deps install`."
    )]
    Deps {
        #[command(subcommand)]
        action: DependencyAction,
    },
    /// Extract C and C++ documentation with Doxygen, MrDocs, QDoc or Sphinx.
    #[command(
        after_help = "Examples\n  easypp doc\n  easypp doc --tests\n  easypp doc --config docs/mrdocs.yml\n  easypp doc --config docs/project.qdocconf\n  easypp doc --config docs/conf.py"
    )]
    Doc {
        /// Document src/tests, including private Qt Test slots and file-local cases, in build/doc-tests.
        #[arg(long, conflicts_with = "config")]
        tests: bool,
        /// Use a trusted Doxyfile, mrdocs.yml, mrdocs.yaml, *.qdocconf or Sphinx conf.py. Defaults to built-in Doxygen settings.
        #[arg(long, value_name = "FILE")]
        config: Option<PathBuf>,
    },
    /// Format the project's code with clang-format.
    Fmt {
        /// Report formatting differences without editing files.
        #[arg(long)]
        check: bool,
    },
    /// Check the project's code with clang-tidy.
    Lint,
    /// Update compile_commands.json and generated sources as files change.
    Watch,
    /// Remove build artifacts and generated dependency metadata.
    #[command(
        after_help = "Without a selection, clean removes the whole build directory.\nExamples\n  easypp clean --linkage static\n  easypp clean --target aarch64-linux-gnu --sysroot DIR\n  easypp clean --environment lab"
    )]
    Clean,
    /// List background jobs, inspect a job ID or manage local and Slurm runs.
    #[cfg(target_os = "linux")]
    Jobs(crate::jobs::Jobs),
    /// Build and install programs, libraries, headers, package metadata, and XDG data.
    #[cfg_attr(
        not(target_os = "linux"),
        command(
            after_help = "Defaults to the install folder in this project. Run the installed programs from bin/."
        )
    )]
    #[cfg_attr(
        target_os = "linux",
        command(
            after_help = "Defaults to /usr/local, with a ~/easypp fallback when permissions block it.\nExample staging install: DESTDIR=/tmp/package easypp install --prefix /usr --release\nCross-target installs require DESTDIR."
        )
    )]
    Install {
        /// Install under this absolute prefix. DESTDIR stages it for packaging.
        #[arg(long, value_name = "DIR")]
        prefix: Option<PathBuf>,
        /// Replace existing files in directories you own. Also prune obsolete files in managed installations.
        #[arg(long = "override")]
        overwrite: bool,
    },
    /// Build and package the installation as .tar.zst, .zip or .deb archives with .sha256 checksums.
    #[cfg(target_os = "linux")]
    #[command(
        after_help = "Defaults to a .tar.zst in build/packages with the files under /usr.
Example: easypp package --format deb --format zip --release"
    )]
    Package {
        /// Package format. Repeat to write several formats.
        #[arg(long, value_enum, value_name = "FORMAT")]
        format: Vec<PackageFormat>,
        /// Directory for the packages and their .sha256 files.
        #[arg(long, value_name = "DIR", default_value = "build/packages")]
        output_dir: PathBuf,
        /// Install under this absolute prefix inside each package.
        #[arg(long, value_name = "DIR", default_value = "/usr")]
        prefix: PathBuf,
    },
    /// Remove files installed from this checkout.
    Uninstall {
        /// Use the same explicit installation prefix as easypp install.
        #[arg(long, value_name = "DIR")]
        prefix: Option<PathBuf>,
    },
    /// Generate CMake build files for the discovered project.
    ExportCmake {
        /// Replace existing files at the generated CMake paths.
        #[arg(long)]
        force: bool,
    },
    /// Change the CUDA architecture saved for this project.
    #[command(after_help = "Example: easypp cuda-arch sm_86")]
    CudaArch {
        /// nvcc target such as sm_86, or default. Omit to choose the detected recommendation.
        #[arg(value_name = "ARCHITECTURE")]
        architecture: Option<String>,
    },
    /// Print shell completion code for easypp.
    #[command(
        after_help = "Example: easypp completions bash > ~/.local/share/bash-completion/completions/easypp"
    )]
    Completions {
        /// Shell to generate completions for.
        #[arg(value_enum)]
        shell: clap_complete::Shell,
    },
}

#[cfg(target_os = "linux")]
#[derive(Clone, Copy, PartialEq, clap::ValueEnum)]
pub enum Backend {
    Local,
    Slurm,
}

#[derive(Args)]
pub struct ProgramArgs {
    /// Target name. Optional if the project has a single executable.
    pub name: Option<String>,
    /// Arguments passed to the program after --.
    #[arg(last = true, value_name = "ARGS")]
    pub args: Vec<OsString>,
}

#[derive(Args)]
pub struct TestArgs {
    /// Override the selected environment's test runner.
    #[arg(long, value_parser = ["native", "reframe"])]
    pub backend: Option<String>,
    #[command(flatten)]
    pub environment: ReportArgs,
    /// Select test names containing FILTER and skip project ReFrame checks.
    pub filter: Option<String>,
    /// List matching executables and ReFrame check paths without building.
    #[arg(long, conflicts_with_all = ["report", "frozen", "timeout", "results", "args"])]
    pub list: bool,
    /// Run this src/bin program in the QEMU guest with --kernel-build.
    #[arg(long, value_name = "NAME")]
    program: Option<String>,
    /// Seconds per test (default 60) or kernel boot and test (default 120).
    #[arg(long, value_name = "SECS", value_parser = value_parser!(u64).range(1..))]
    pub timeout: Option<u64>,
    /// Write test outcomes to a new file. Use .md for Markdown or .json for JSON.
    #[arg(long, value_name = "FILE")]
    pub results: Option<PathBuf>,
    /// Arguments passed to each test executable after --.
    #[arg(last = true, value_name = "ARGS")]
    pub args: Vec<String>,
}

impl TestArgs {
    /// None selects the native runner. A filtered invocation runs only portable tests.
    pub fn reframe(
        &self,
        root: &std::path::Path,
        opts: &Options,
    ) -> Result<Option<Vec<PathBuf>>, String> {
        use easypp_runner::testrun;
        let enabled = match &self.backend {
            Some(backend) => backend == "reframe",
            None => testrun::uses_reframe(root, opts)?,
        };
        if !enabled {
            return Ok(None);
        }
        if opts.cross.is_some() || opts.board.is_some() {
            return Err(
                "ReFrame requires a native host build. Use --backend native for cross targets."
                    .into(),
            );
        }
        let checks = if self.filter.is_none() {
            testrun::reframe_checks(root)?
        } else {
            Vec::new()
        };
        Ok(Some(checks))
    }

    pub fn name_filter(&self) -> NameFilter {
        self.filter
            .clone()
            .map_or(NameFilter::All, NameFilter::Contains)
    }

    pub fn no_matches(&self) -> String {
        match &self.filter {
            Some(filter) => format!("no tests found matching '{filter}'"),
            None => "no tests found".to_owned(),
        }
    }
}

#[derive(Args)]
pub struct ReportArgs {
    /// Write a JSON report of the build environment and selected dependencies.
    #[arg(long)]
    pub report: bool,
    /// Check the build environment against a saved report before compiling.
    #[arg(long, value_name = "REPORT", conflicts_with = "report")]
    pub frozen: Option<PathBuf>,
}

#[derive(Subcommand)]
pub enum DependencyAction {
    /// Add packages to easypp.conf with a provider flag, or to conanfile.txt by default.
    #[command(
        after_help = "Examples\n  easypp deps add zlib/1.3.1 --release\n  easypp deps add --vcpkg fmt\n  easypp deps add --mxe zlib --target x86_64-w64-mingw32.static"
    )]
    Add {
        #[command(flatten)]
        provider: PackageProvider,
        /// Provider-specific package specifications, such as zlib/1.3.1 for Conan.
        #[arg(required = true, value_name = "PACKAGE")]
        references: Vec<String>,
        #[command(flatten)]
        install: ConanArgs,
    },
    /// Install source dependencies from easypp.conf and any selected package manifest.
    #[command(after_help = "Example: easypp deps install --release")]
    Install(ConanArgs),
}

#[derive(Args)]
#[group(multiple = false)]
pub struct PackageProvider {
    /// Record Conan references such as fmt/11.0.2.
    #[arg(long)]
    conan: bool,
    /// Record vcpkg port names such as fmt.
    #[arg(long, conflicts_with = "build_missing")]
    vcpkg: bool,
    /// Record Spack specs such as hdf5+mpi.
    #[arg(long, conflicts_with = "build_missing")]
    spack: bool,
    /// Record MXE recipe names for the selected --target.
    #[arg(long, conflicts_with = "build_missing")]
    mxe: bool,
}

impl PackageProvider {
    pub fn selected(&self) -> Option<easypp_core::project_config::DependencyManagerKind> {
        use easypp_core::project_config::DependencyManagerKind::*;
        [
            (self.conan, Conan),
            (self.vcpkg, Vcpkg),
            (self.spack, Spack),
            (self.mxe, Mxe),
        ]
        .into_iter()
        .find_map(|(on, provider)| on.then_some(provider))
    }
}

#[derive(Args)]
pub struct ConanArgs {
    /// Ask Conan to build package binaries that are unavailable.
    #[arg(long)]
    pub build_missing: bool,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn unique_subcommand_prefixes_are_inferred() {
        assert!(matches!(
            Cli::try_parse_from(["easypp", "r"]).unwrap().command,
            Actions::Run { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["easypp", "b", "--release"])
                .unwrap()
                .command,
            Actions::Build { .. }
        ));
        assert!(matches!(
            Cli::try_parse_from(["easypp", "deps", "i"])
                .unwrap()
                .command,
            Actions::Deps {
                action: DependencyAction::Install(_)
            }
        ));
        assert!(Cli::try_parse_from(["easypp", "i"]).is_err());
    }
}
