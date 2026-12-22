//! Project-local batch jobs. Only the supervisor that spawned a process may signal it.
#![cfg(target_os = "linux")]

mod accounting;
mod archive;
mod array;
mod attempts;
mod history;
mod local;
mod records;
mod snapshot;
mod storage;

pub use archive::{archive, restore};
pub use history::status;
pub use storage::{clean, usage};

use self::array::Array;
use easypp_build::{
    project::{Project, Target},
    report::{self, TargetKind},
};
use easypp_core::{generated, layout, options::Options, process};
use easypp_hpc::slurm;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::ffi::OsString;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{SystemTime, UNIX_EPOCH};
use std::{env, fs, io};

pub const WORKER: &str = "--easypp-worker";
const HISTORY: &str = ".easypp-experiments";
const LOCAL: &str = "local-";

fn user_id() -> u32 {
    rustix::process::geteuid().as_raw()
}

#[cfg_attr(test, derive(Default))]
#[derive(Serialize, Deserialize)]
struct Job {
    id: String,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    restored: bool,
    // Older sbatch scripts write to the checkout, even if they start after an upgrade.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    submission_logs: bool,
    // Frozen workers from older submissions can only restart from loose files.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    grouped_tasks: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    cluster: Option<String>,
    build_job_id: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    build_cluster: Option<String>,
    backend: String,
    git_commit: Option<String>,
    target: Option<String>,
    run_args: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    project_environment: Option<String>,
    easypp_version: String,
    #[serde(default, skip_serializing_if = "String::is_empty")]
    easypp_sha256: String,
    sha256: String,
    environment: bool,
    submitted: u64,
    cwd: PathBuf,
    array: Option<String>,
}

fn recorded_args(args: &[OsString]) -> Vec<Value> {
    args.iter()
        .map(|s| {
            s.to_str()
                .map_or_else(|| json!({"bytes":s.as_encoded_bytes()}), |s| json!(s))
        })
        .collect()
}

impl Job {
    fn check_args(&self, args: &[OsString]) -> io::Result<()> {
        if self.run_args != recorded_args(args) {
            return Err(io::Error::other(
                "worker arguments differ from the frozen submission",
            ));
        }
        Ok(())
    }

    fn task_id(&self, index: Option<u32>) -> String {
        index.map_or_else(|| self.id.clone(), |i| format!("{}_{i}", self.id))
    }

    fn slurm_log(&self, root: &Path, dir: &Path, id: &str, task: &Task) -> PathBuf {
        if self.submission_logs {
            return task.log(dir, id);
        }
        slurm::log_path(root, id)
    }
}

#[derive(Clone, Serialize, Deserialize, Default)]
struct Task {
    #[serde(default)]
    restart_count: u32,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous_attempts: Vec<Value>,
    // Compaction must round-trip fields from newer workers.
    #[serde(flatten)]
    extra: std::collections::BTreeMap<String, Value>,
    state: String,
    started: Option<u64>,
    finished: Option<u64>,
    exit: Option<i32>,
    #[serde(default)]
    usage: Option<Value>,
    build_key: Option<String>,
    allocation: Option<Value>,
}

fn now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = generated::open_generated(path)?;
    Ok(serde_json::from_reader(io::BufReader::new(file))?)
}

fn write(path: &Path, data: &impl Serialize) -> io::Result<()> {
    generated::publish(path, &serde_json::to_string_pretty(data)?, true)
}

fn project() -> Result<PathBuf, String> {
    layout::find_root(&env::current_dir().map_err(|e| e.to_string())?)
}

pub enum Backend {
    Auto,
    Local,
    Slurm,
}

/// A batch request with the worker arguments already encoded by the CLI.
pub struct Submission {
    pub environment: Option<String>,
    pub backend: Backend,
    pub array: Option<String>,
    pub target: Option<String>,
    pub jobs: Option<std::num::NonZeroUsize>,
    pub provision: bool,
    pub args: Vec<OsString>,
    pub env_file: Option<PathBuf>,
}

pub fn submit(request: Submission) -> Result<String, String> {
    let Submission {
        environment,
        backend,
        array,
        target,
        jobs,
        provision,
        mut args,
        env_file,
    } = request;
    let cwd = env::current_dir().map_err(|e| e.to_string())?;
    let root = layout::find_root(&cwd)?;
    // Keep the manifests and the copies they select together through freeze.
    // Release before talking to the scheduler or starting a local worker.
    let source_lock = layout::lock(&root)?;
    if !root.join(layout::BIN_DIR).is_dir() {
        return Err("submit requires a native executable under src/bin".into());
    }
    let scheduler = match backend {
        Backend::Slurm => true,
        Backend::Local => false,
        Backend::Auto => {
            process::in_path("sbatch")
                || env::var_os("SLURM_CLUSTER_NAME").is_some()
                || env::var_os("SLURM_CONF").is_some()
        }
    };
    let environment =
        easypp_core::project_config::select_environment(&root, environment.as_deref(), scheduler)?;
    let cluster = scheduler
        || matches!(backend, Backend::Auto) && slurm::configured(&root, environment.as_deref())?;
    // The worker may start in a different allocation or with different modules.
    // The stored arguments also participate in the experiment build key.
    if let Some(name) = &environment {
        args.splice(0..0, ["--environment".into(), name.into()]);
    }
    Array::parse(array.as_deref()).map_err(|e| e.to_string())?;
    // Capture external checkouts now, including uncommitted local changes.
    let sources = easypp_core::project_config::Sources::new(&root)?;
    use easypp_provision::dependency::sources::{self, Mode};
    let config = sources::prepare(&root, sources, Mode::for_build(provision))?;
    if !cluster {
        args.splice(0..0, ["--backend".into(), "local".into()]);
    }
    let history = root.join(HISTORY);
    let cwd = cwd.strip_prefix(&root).unwrap().to_path_buf();
    let (dir, mut job) = (|| -> io::Result<_> {
        generated::ensure_ignored_directory(&history)?;
        storage::collect_if_due(&history);
        let _lease = storage::lease(&history)?;
        let dir = tempfile::Builder::new()
            .prefix(if cluster { "slurm-" } else { LOCAL })
            .rand_bytes(12)
            .permissions(fs::Permissions::from_mode(0o700))
            .tempdir_in(&history)?;
        let (sha256, easypp_sha256) =
            snapshot::freeze(&root, dir.path(), env_file.as_deref(), jobs, &config)?;
        drop(source_lock);
        let job = Job {
            restored: false,
            id: dir
                .path()
                .file_name()
                .unwrap()
                .to_string_lossy()
                .into_owned(),
            cluster: None,
            submission_logs: cluster,
            grouped_tasks: cluster && array.is_some(),
            build_job_id: None,
            build_cluster: None,
            submitted: now(),
            backend: if cluster { "slurm" } else { "local" }.into(),
            target: target.or_else(|| {
                let entries =
                    layout::sorted_entries(&dir.path().join("source").join(layout::BIN_DIR));
                let mut names = entries
                    .iter()
                    .filter_map(|path| easypp_core::source::executable_name(path));
                let name = names.next()?;
                names.next().is_none().then_some(name)
            }),
            easypp_version: env!("CARGO_PKG_VERSION").into(),
            easypp_sha256,
            run_args: recorded_args(&args),
            project_environment: environment.clone(),
            git_commit: gix::discover(&root)
                .ok()
                .and_then(|repo| repo.head_id().ok().map(|id| id.to_string())),
            cwd,
            array,
            sha256,
            environment: env_file.is_some(),
        };
        if cluster {
            write(&dir.path().join("job.json"), &job)?;
        }
        Ok((dir, job))
    })()
    .map_err(|e| format!("cannot snapshot project: {e}"))?;
    args.insert(0, WORKER.into());
    if cluster {
        use slurm::Submission;
        let kind = if job.array.is_some() {
            Submission::Build
        } else {
            Submission::Single
        };
        if job.array.is_some() {
            args.insert(1, "--build-only".into());
        }
        let first = slurm::submit(
            &root,
            dir.path(),
            &job.easypp_sha256,
            &args,
            kind,
            environment.as_deref(),
        )?;
        // Once the first request succeeds the scheduler owns a reference to
        // this snapshot, even if the second submission is rejected.
        let dir = dir.keep();
        let accepted = |id: Option<slurm::Submitted>| {
            id.ok_or_else(|| format!(
            "sbatch succeeded but returned an unexpected job ID. Snapshot retained at {}. Check squeue before resubmitting.",dir.display()))
        };
        let mut submitted = accepted(first)?;
        if let Some(indices) = job.array.as_deref() {
            let id = submitted.id;
            job.build_job_id = Some(id);
            job.build_cluster = submitted.cluster;
            eprintln!(
                "Slurm build job {id}, log {}",
                slurm::log_path(&dir, &id.to_string()).display()
            );
            write(&dir.join("job.json"), &job)
                .map_err(|e| format!("build job {id} submitted but cannot record it: {e}"))?;
            args.remove(1);
            submitted = accepted(
                slurm::submit(
                    &root,
                    &dir,
                    &job.easypp_sha256,
                    &args,
                    Submission::Array(indices, id),
                    environment.as_deref(),
                )
                .map_err(|e| {
                    format!("build job {id} was accepted, array submission failed: {e}")
                })?,
            )?;
        }
        let id = submitted.id;
        job.id = id.to_string();
        job.cluster = submitted.cluster;
        if let Err(e) = write(&dir.join("job.json"), &job) {
            eprintln!("Slurm accepted job {id}, but saving the job ID failed: {e}");
        }
    } else {
        local::submit(dir.path(), &job, args)
            .map_err(|e| format!("cannot submit local job: {e}"))?;
        let _ = dir.keep();
    }
    Ok(job.id)
}

pub fn worker(args: Vec<OsString>) -> io::Result<ExitCode> {
    let dir = env::current_dir()?;
    let _lease = storage::lease(
        dir.parent()
            .ok_or_else(|| io::Error::other("missing experiment history"))?,
    )?;
    let job: Job = read(&dir.join("job.json"))?;
    if job.restored {
        return Err(io::Error::other("restored experiments are offline"));
    }
    if job.id.starts_with(LOCAL) {
        job.check_args(&args)?;
        local::worker(&dir, &job, &args)?;
        return Ok(ExitCode::SUCCESS);
    }
    let (base, index, args) = if args.first().is_some_and(|arg| arg == "--build-only") {
        if job.array.is_none() {
            return Err(io::Error::other("only arrays have a preparation job"));
        }
        (dir.join("prepare"), None, &args[1..])
    } else {
        let index = job.array.as_deref().map(Array::worker_index).transpose()?;
        (task_path(&dir, index), index, args.as_slice())
    };
    let mut task = attempts::begin(&job, &dir, &base, index)?;
    let result = job
        .check_args(args)
        .and_then(|()| snapshot::prepare(&job, &base, index, args, &mut task))
        .and_then(|mut cmd| cmd.status());
    task.finish(result.as_ref().ok());
    records::save(&base, index, &task)?;
    result.map(process::exit_code)
}

impl Task {
    fn load(base: &Path) -> io::Result<Self> {
        match read(&base.with_extension("json")) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(Task {
                state: "PENDING".into(),
                ..Task::default()
            }),
            other => other,
        }
    }

    fn finish(&mut self, status: Option<&std::process::ExitStatus>) {
        self.finished = Some(now());
        self.exit = status.and_then(|s| s.code());
        self.state = if status.is_some_and(|s| s.success()) {
            "COMPLETED"
        } else {
            "FAILED"
        }
        .into();
    }
}

fn task_path(dir: &Path, index: Option<u32>) -> PathBuf {
    dir.join(index.map_or_else(|| "main".into(), |n| n.to_string()))
}

pub fn cancel(id: &str) -> Result<ExitCode, String> {
    if !id.starts_with(LOCAL) {
        if let Ok(root) = project() {
            history::check_cancel_target(&root, id).map_err(|e| e.to_string())?;
        }
        return slurm::cancel(id).map(process::exit_code);
    }
    local::cancel(&project()?, id).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}

pub fn logs(id: Option<&str>, submission: Option<&str>) -> Result<ExitCode, String> {
    let root = project()?;
    let slurm_id = id.filter(|s| !s.starts_with(LOCAL));
    let path = if let Some(job) = slurm_id {
        history::slurm_log(&root, job, submission)?
    } else if submission.is_some() {
        return Err("--submission requires a Slurm job ID".into());
    } else {
        latest_log(&root, id).map_err(|e| e.to_string())?
    };
    let mut log = generated::open_generated(&path).map_err(|e| {
        if let Some(job) = slurm_id && e.kind() == io::ErrorKind::NotFound {
            return format!("No log found for Slurm job {job}. Output may be unavailable until it starts. Check `easypp jobs {job}`.");
        }
        format!("cannot read {}: {e}", path.display())
    })?;
    io::copy(&mut log, &mut io::stdout().lock()).map_err(|e| e.to_string())?;
    Ok(ExitCode::SUCCESS)
}

fn latest_log(root: &Path, id: Option<&str>) -> io::Result<PathBuf> {
    let mut files = vec![];
    if id.is_none()
        && let Some(path) = slurm::latest_log(root)?
    {
        files.push(path);
    }
    for (dir, job, index) in history::records(root, id)? {
        if job.backend != "local" {
            if job.submission_logs
                && let Some(path) = slurm::latest_log(&dir)?
            {
                files.push(path);
            }
            continue;
        }
        for task in history::tasks(&job, index)? {
            let path = task_path(&dir, task).with_extension("out");
            if path.is_file() {
                files.push(path);
            }
        }
    }
    files
        .into_iter()
        .max_by_key(|p| p.metadata().and_then(|m| m.modified()).ok())
        .ok_or_else(|| io::Error::other("no experiment output available yet"))
}

pub fn record_build(
    bundle: &Path,
    project: &Project,
    opts: &Options,
    target: &Target,
    executable_sha256: &str,
    work: &easypp_build::builder::BuildWork,
) -> Result<(), String> {
    let mut report = report::snapshot(project, opts, &[target], TargetKind::Programs)?;
    report["executable_sha256"] = json!(executable_sha256);
    report["available_cpus"] = json!(std::thread::available_parallelism().ok());
    report["cpu"] = json!(fs::read_to_string("/proc/cpuinfo").ok().and_then(|info| {
        info.lines()
            .filter_map(|s| s.split_once(':'))
            .find(|(k, _)| k.trim() == "model name")
            .map(|(_, v)| v.trim().to_owned())
    }));
    report["allocation"] = allocation();
    report["work"] = json!(work);
    write(&bundle.join("build.json"), &report).map_err(|e| e.to_string())
}

fn allocation() -> Value {
    let mut allocation = Value::Null;
    for name in [
        "SLURM_CLUSTER_NAME",
        "SLURM_JOB_ID",
        "SLURM_ARRAY_JOB_ID",
        "SLURM_ARRAY_TASK_ID",
        "SLURM_JOB_NODELIST",
        "SLURM_NTASKS",
        "SLURM_CPUS_PER_TASK",
        "SLURM_JOB_GPUS",
        "SLURM_MEM_PER_NODE",
    ] {
        if let Ok(value) = env::var(name) {
            allocation[name] = json!(value);
        }
    }
    allocation
}
