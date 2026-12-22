//! Load environment assignments before toolchain detection or worker startup.

use easypp_core::{generated, layout, toolchain};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::env;
use std::io::{ErrorKind, Read};
#[cfg(unix)]
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::process::Command;

// Keep this on argv through Lmod and Slurm re-entry without inheriting it in
// unrelated processes that start easypp with their own arguments.
pub(crate) const REEXEC_ARGUMENT: &str = "--easypp-environment-loaded";

pub(crate) fn assignments(
    root: Option<&Path>,
    explicit: Option<&Path>,
) -> Result<BTreeMap<String, String>, String> {
    let mut values = BTreeMap::new();
    if let Some(root) = root {
        values = read(&root.join(".env"), false)?;
    }
    if let Some(path) = explicit {
        values.extend(read(path, true)?);
    }
    Ok(values)
}

fn command(values: BTreeMap<String, String>) -> Result<Command, String> {
    let executable =
        env::current_exe().map_err(|error| format!("cannot locate easypp: {error}"))?;
    let mut command = Command::new(executable);
    command.arg(REEXEC_ARGUMENT).args(env::args_os().skip(1));
    if values.is_empty() {
        return Ok(command);
    }
    let mut hash = Sha256::new();
    for (name, value) in &values {
        hash.update(name.as_bytes());
        hash.update([0]);
        hash.update(value.as_bytes());
        hash.update([0]);
    }

    command
        .envs(values)
        .env(toolchain::ENV_FILE_ID, format!("{:x}", hash.finalize()));
    Ok(command)
}

pub(crate) fn watch_command(root: &Path, explicit: Option<&Path>) -> Result<Command, String> {
    command(assignments(Some(root), explicit)?)
}

pub(crate) fn apply(explicit: Option<&Path>, project: bool) -> Result<(), String> {
    let current = env::current_dir().map_err(|error| error.to_string())?;
    let root = layout::find_root(&current).ok().filter(|_| project);
    let values = assignments(root.as_deref(), explicit)?;
    if values.is_empty() {
        return Ok(());
    }
    let mut command = command(values)?;
    #[cfg(unix)]
    let error = command.exec();
    #[cfg(not(unix))]
    let error = match command.status() {
        Ok(status) => std::process::exit(status.code().unwrap_or(1)),
        Err(error) => error,
    };
    Err(format!(
        "cannot start easypp with the selected environment: {error}"
    ))
}

fn read(path: &Path, required: bool) -> Result<BTreeMap<String, String>, String> {
    let mut file = match generated::open_regular(path) {
        Ok(file) => file,
        Err(error) if !required && error.kind() == ErrorKind::NotFound => {
            return Ok(BTreeMap::new());
        }
        Err(error) => return Err(format!("cannot read {}: {error}", path.display())),
    };
    let mut text = String::new();
    file.read_to_string(&mut text)
        .map_err(|error| format!("cannot read {}: {error}", path.display()))?;
    let mut values = BTreeMap::new();
    for (index, line) in text.trim_start_matches('\u{feff}').lines().enumerate() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let error = |message| format!("{}:{}: {message}", path.display(), index + 1);
        let assignment = line.strip_prefix("export ").unwrap_or(line);
        let (name, value) = assignment
            .split_once('=')
            .ok_or_else(|| error("expected NAME=value"))?;
        let name = name.trim();
        if !name.starts_with(|c: char| c.is_ascii_alphabetic() || c == '_')
            || !name.bytes().all(|c| c.is_ascii_alphanumeric() || c == b'_')
        {
            return Err(error("invalid environment variable name"));
        }
        let value = parse_value(value.trim()).map_err(error)?;
        if value.contains('\0') {
            return Err(error("environment values cannot contain NUL bytes"));
        }
        let name = if cfg!(windows) {
            name.to_ascii_uppercase()
        } else {
            name.to_owned()
        };
        values.insert(name, value);
    }
    Ok(values)
}

fn parse_value(input: &str) -> Result<String, &'static str> {
    if let Some(quote @ ('\'' | '"')) = input.chars().next() {
        let mut rest = input[1..].chars();
        let mut value = String::new();
        while let Some(c) = rest.next() {
            if c == quote {
                let tail = rest.as_str().trim_start();
                return if tail.is_empty() || tail.starts_with('#') {
                    Ok(value)
                } else {
                    Err("unexpected text after quoted value")
                };
            }
            if c == '\\' && quote == '"' {
                match rest.next() {
                    Some(c @ ('\\' | '"')) => value.push(c),
                    Some(c) => {
                        value.push('\\');
                        value.push(c);
                    }
                    None => break,
                }
            } else {
                value.push(c);
            }
        }
        return Err("unterminated quoted value");
    }
    let end = input
        .match_indices('#')
        .find_map(|(index, _)| {
            (index == 0 || input[..index].ends_with(char::is_whitespace)).then_some(index)
        })
        .unwrap_or(input.len());
    Ok(input[..end].trim_end().to_owned())
}
