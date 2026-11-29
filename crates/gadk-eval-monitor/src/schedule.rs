// Copyright 2026 Chris Olson
//
// Licensed under the Apache License, Version 2.0 (the "License");
// you may not use this file except in compliance with the License.
// You may obtain a copy of the License at
//
//     http://www.apache.org/licenses/LICENSE-2.0
//
// Unless required by applicable law or agreed to in writing, software
// distributed under the License is distributed on an "AS IS" BASIS,
// WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
// See the License for the specific language governing permissions and
// limitations under the License.

//! `gadk-eval schedule`: a `monitor`, `guard`, `guards` or `alerts` command line as a Cloud Run
//! job started by a Cloud Scheduler trigger.
//!
//! A [`ScheduleRequest`] names the job, its cron schedule, region, service account, image
//! ([`ImageSource`]) and the command it runs. [`deploy`] checks it
//! ([`ScheduleRequest::validate`]) and makes the `gcloud` calls through a [`CommandRunner`]
//! ([`GcloudRunner`] runs the real `gcloud`): the project from `gcloud config get-value
//! project` unless given, the image (built with Cloud Build from [`dockerfile`] when a
//! repository's image is missing), `gcloud run jobs deploy`, then `gcloud scheduler jobs
//! create http` or `update http`. [`dry_run`] prints those commands instead of running them.

use std::collections::HashSet;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::{SystemTime, UNIX_EPOCH};

use futures::future::BoxFuture;

/// The commands `schedule` can deploy.
const SCHEDULABLE: [&str; 4] = ["monitor", "guard", "guards", "alerts"];

/// The candidate list delimiters of [`list_flag`], in the order they are tried.
const DELIMITERS: &str = "@|~#;:+%";

/// The default Cloud Scheduler time zone.
pub const DEFAULT_TIME_ZONE: &str = "Etc/UTC";

/// The crate version: the tag of a repository's image and the version its Dockerfile installs.
const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How many stderr lines a `gcloud` failure keeps (the last ones).
const STDERR_LINES: usize = 20;

/// Where the job's image comes from.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum ImageSource {
    /// An image reference used unchanged; it must have `gadk-eval` on `PATH`.
    Image(String),
    /// An Artifact Registry repository in the job's region: the image is
    /// `<region>-docker.pkg.dev/<project>/<repository>/gadk-eval:<crate version>`, built with
    /// Cloud Build when it is missing.
    Repository(String),
}

/// A `schedule` failure: its message, which the CLI prints as `gadk-eval: schedule: <message>`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ScheduleError(String);

impl ScheduleError {
    /// An error with `message`.
    pub fn new(message: impl Into<String>) -> Self {
        Self(message.into())
    }
}

impl std::fmt::Display for ScheduleError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ScheduleError {}

/// What `gadk-eval schedule` deploys: a Cloud Run job `name` running `command` (a `gadk-eval`
/// command line without the program name) and the Cloud Scheduler job of the same name that
/// starts it on `schedule`.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub struct ScheduleRequest {
    /// The Cloud Run job and Cloud Scheduler job name.
    pub name: String,
    /// The cron schedule, such as `0 * * * *`.
    pub schedule: String,
    /// The region of both jobs (and of the image's Artifact Registry repository).
    pub region: String,
    /// The service account the job runs as and the trigger authenticates as.
    pub service_account: String,
    /// The project; `None` means `gcloud config get-value project`.
    pub project: Option<String>,
    /// Where the image comes from.
    pub image: ImageSource,
    /// The trigger's time zone (default [`DEFAULT_TIME_ZONE`]).
    pub time_zone: String,
    /// The job's task timeout, such as `30m`; `None` keeps Cloud Run's default.
    pub task_timeout: Option<String>,
    /// Environment variables, in order.
    pub env: Vec<(String, String)>,
    /// Secret Manager secrets as environment variables: `(VAR, name:version)`, in order.
    pub secrets: Vec<(String, String)>,
    /// The `gadk-eval` command line the job runs, without the program name.
    pub command: Vec<String>,
}

impl ScheduleRequest {
    /// A request with no project (`gcloud`'s default), time zone [`DEFAULT_TIME_ZONE`], no task
    /// timeout, no environment variables and no secrets.
    pub fn new(
        name: impl Into<String>,
        schedule: impl Into<String>,
        region: impl Into<String>,
        service_account: impl Into<String>,
        image: ImageSource,
        command: Vec<String>,
    ) -> Self {
        Self {
            name: name.into(),
            schedule: schedule.into(),
            region: region.into(),
            service_account: service_account.into(),
            project: None,
            image,
            time_zone: DEFAULT_TIME_ZONE.to_owned(),
            task_timeout: None,
            env: Vec::new(),
            secrets: Vec::new(),
            command,
        }
    }

    /// Sets the project.
    pub fn with_project(mut self, project: impl Into<String>) -> Self {
        self.project = Some(project.into());
        self
    }

    /// Sets the trigger's time zone.
    pub fn with_time_zone(mut self, time_zone: impl Into<String>) -> Self {
        self.time_zone = time_zone.into();
        self
    }

    /// Sets the job's task timeout (a `gcloud` duration such as `30m`).
    pub fn with_task_timeout(mut self, task_timeout: impl Into<String>) -> Self {
        self.task_timeout = Some(task_timeout.into());
        self
    }

    /// Adds the environment variable `var` = `value`.
    pub fn with_env(mut self, var: impl Into<String>, value: impl Into<String>) -> Self {
        self.env.push((var.into(), value.into()));
        self
    }

    /// Adds the secret `name_version` (`name` or `name:version`; `:latest` is appended when it
    /// has no `:`) as the environment variable `var`.
    pub fn with_secret(mut self, var: impl Into<String>, name_version: impl Into<String>) -> Self {
        let mut value = name_version.into();
        if !value.contains(':') {
            value.push_str(":latest");
        }
        self.secrets.push((var.into(), value));
        self
    }

    /// Checks the job name, that no required value (`--schedule`, `--region`,
    /// `--service-account`, `--time-zone`, the image or repository, and the project and task
    /// timeout when given) is empty, every environment variable and secret, that no variable is
    /// given twice, that the command is `monitor`, `guard`, `guards` or `alerts`, and that the
    /// command, the environment variables and the secrets can each be passed as one `gcloud` list
    /// flag ([`list_flag`]). It does not parse the command's own flags.
    pub fn validate(&self) -> Result<(), ScheduleError> {
        check_name(&self.name)?;
        let (image_flag, image_value) = match &self.image {
            ImageSource::Image(image) => ("--image", image),
            ImageSource::Repository(repository) => ("--repository", repository),
        };
        let required = [
            ("--schedule", Some(&self.schedule)),
            ("--region", Some(&self.region)),
            ("--service-account", Some(&self.service_account)),
            ("--time-zone", Some(&self.time_zone)),
            ("--project", self.project.as_ref()),
            ("--task-timeout", self.task_timeout.as_ref()),
            (image_flag, Some(image_value)),
        ];
        for (flag, value) in required {
            if value.is_some_and(|v| v.is_empty()) {
                return Err(ScheduleError::new(format!("{flag} must not be empty")));
            }
        }
        for (var, value) in &self.env {
            if !valid_var(var) || value.is_empty() {
                return Err(item_error("--env", &format!("{var}={value}")));
            }
        }
        for (var, value) in &self.secrets {
            if !valid_var(var) || !valid_secret(value) {
                return Err(item_error("--secret", &format!("{var}={value}")));
            }
        }
        let mut seen = HashSet::new();
        for (var, _) in self.env.iter().chain(&self.secrets) {
            if !seen.insert(var.as_str()) {
                return Err(ScheduleError::new(format!("duplicate variable {var}")));
            }
        }
        let word = self.command.first().map_or("", String::as_str);
        if !SCHEDULABLE.contains(&word) {
            return Err(ScheduleError::new(format!(
                "cannot schedule \"{word}\": use monitor, guard, guards or alerts"
            )));
        }
        list_flag("--args", &self.command)?;
        list_flag("--set-env-vars", &pairs(&self.env))?;
        list_flag("--set-secrets", &pairs(&self.secrets))?;
        Ok(())
    }
}

/// Checks a job name: 1-63 lowercase letters, digits and hyphens, starting with a letter and not
/// ending with a hyphen.
pub(crate) fn check_name(name: &str) -> Result<(), ScheduleError> {
    let ok = name.len() <= 63
        && name.starts_with(|c: char| c.is_ascii_lowercase())
        && !name.ends_with('-')
        && name
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-');
    if ok {
        Ok(())
    } else {
        Err(ScheduleError::new(format!(
            "invalid job name \"{name}\": use 1-63 lowercase letters, digits and hyphens, \
             starting with a letter and not ending with a hyphen"
        )))
    }
}

/// Splits the `--env` or `--secret` (`flag`) value `raw` at its first `=` into `(VAR, value)`
/// and checks both halves as [`ScheduleRequest::validate`] does, with `raw` in the error.
pub(crate) fn parse_assignment(flag: &str, raw: &str) -> Result<(String, String), ScheduleError> {
    let Some((var, value)) = raw.split_once('=') else {
        return Err(item_error(flag, raw));
    };
    let value_ok = if flag == "--secret" {
        valid_secret(value)
    } else {
        !value.is_empty()
    };
    if valid_var(var) && value_ok {
        Ok((var.to_owned(), value.to_owned()))
    } else {
        Err(item_error(flag, raw))
    }
}

/// `invalid <flag> "<raw>": expected …` for `--env` or `--secret`.
fn item_error(flag: &str, raw: &str) -> ScheduleError {
    let expected = if flag == "--secret" {
        "VAR=name[:version]"
    } else {
        "VAR=value"
    };
    ScheduleError::new(format!("invalid {flag} \"{raw}\": expected {expected}"))
}

/// `^[A-Z_][A-Z0-9_]*$`.
fn valid_var(var: &str) -> bool {
    var.starts_with(|c: char| c.is_ascii_uppercase() || c == '_')
        && var
            .chars()
            .all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_')
}

/// `name` or `name:version`, both non-empty.
fn valid_secret(value: &str) -> bool {
    match value.split_once(':') {
        Some((name, version)) => !name.is_empty() && !version.is_empty(),
        None => !value.is_empty(),
    }
}

/// The Dockerfile Cloud Build builds the `gadk-eval` image from: crate `version` installed from
/// crates.io.
pub fn dockerfile(version: &str) -> String {
    format!(
        "FROM rust:1.95-slim-trixie AS build\n\
         RUN cargo install gadk-eval-monitor --version {version} --locked --root /out\n\
         \n\
         FROM debian:trixie-slim\n\
         RUN apt-get update \\\n    \
         && apt-get install -y --no-install-recommends ca-certificates \\\n    \
         && rm -rf /var/lib/apt/lists/*\n\
         COPY --from=build /out/bin/gadk-eval /usr/local/bin/gadk-eval\n\
         ENTRYPOINT [\"gadk-eval\"]\n"
    )
}

/// `<flag>=^<D>^<item><D><item>…` (`gcloud topic escaping`), with `<D>` the first character of
/// `@|~#;:+%` that appears in no item.
pub fn list_flag(flag: &str, items: &[String]) -> Result<String, ScheduleError> {
    let Some(d) = DELIMITERS
        .chars()
        .find(|d| !items.iter().any(|item| item.contains(*d)))
    else {
        return Err(ScheduleError::new(format!(
            "cannot pass {flag}: every delimiter character {DELIMITERS} appears in its values"
        )));
    };
    Ok(format!("{flag}=^{d}^{}", items.join(&d.to_string())))
}

/// `<region>-docker.pkg.dev/<project>/<repository>/gadk-eval:<version>`.
fn image_ref(region: &str, project: &str, repository: &str, version: &str) -> String {
    format!("{region}-docker.pkg.dev/{project}/{repository}/gadk-eval:{version}")
}

/// Owned `gcloud` arguments.
fn words(args: &[&str]) -> Vec<String> {
    args.iter().map(|a| (*a).to_owned()).collect()
}

/// `config get-value project`.
fn project_args() -> Vec<String> {
    words(&["config", "get-value", "project"])
}

/// `artifacts docker images describe <image> --project <project>`.
fn describe_image_args(image: &str, project: &str) -> Vec<String> {
    words(&[
        "artifacts",
        "docker",
        "images",
        "describe",
        image,
        "--project",
        project,
    ])
}

/// `builds submit <dir> --tag <image> …`.
fn build_args(dir: &str, image: &str, project: &str, region: &str) -> Vec<String> {
    words(&[
        "builds",
        "submit",
        dir,
        "--tag",
        image,
        "--project",
        project,
        "--region",
        region,
        "--timeout",
        "3600s",
        "--machine-type",
        "e2-highcpu-8",
    ])
}

/// `run jobs deploy <name> …`: one task, no retries, `gadk-eval` with the request's command,
/// and the request's environment variables and secrets (or none).
fn deploy_args(
    req: &ScheduleRequest,
    project: &str,
    image: &str,
) -> Result<Vec<String>, ScheduleError> {
    let mut args = words(&[
        "run",
        "jobs",
        "deploy",
        &req.name,
        "--project",
        project,
        "--region",
        &req.region,
        "--image",
        image,
        "--service-account",
        &req.service_account,
        "--tasks",
        "1",
        "--max-retries",
        "0",
    ]);
    if let Some(timeout) = &req.task_timeout {
        args.extend(words(&["--task-timeout", timeout]));
    }
    args.extend(words(&["--command", "gadk-eval"]));
    args.push(list_flag("--args", &req.command)?);
    args.push(if req.env.is_empty() {
        "--clear-env-vars".to_owned()
    } else {
        list_flag("--set-env-vars", &pairs(&req.env))?
    });
    args.push(if req.secrets.is_empty() {
        "--clear-secrets".to_owned()
    } else {
        list_flag("--set-secrets", &pairs(&req.secrets))?
    });
    Ok(args)
}

/// `K=V` for each pair.
fn pairs(pairs: &[(String, String)]) -> Vec<String> {
    pairs.iter().map(|(k, v)| format!("{k}={v}")).collect()
}

/// `scheduler jobs describe <name> --project <project> --location <region>`.
fn describe_trigger_args(req: &ScheduleRequest, project: &str) -> Vec<String> {
    words(&[
        "scheduler",
        "jobs",
        "describe",
        &req.name,
        "--project",
        project,
        "--location",
        &req.region,
    ])
}

/// `scheduler jobs create http …` (`create`) or `scheduler jobs update http …`: a `POST` to the
/// job's `:run` URL with an OAuth token of the job's service account.
fn trigger_args(create: bool, req: &ScheduleRequest, project: &str) -> Vec<String> {
    let uri = format!(
        "https://run.googleapis.com/v2/{}:run",
        job_path(project, &req.region, &req.name)
    );
    words(&[
        "scheduler",
        "jobs",
        if create { "create" } else { "update" },
        "http",
        &req.name,
        "--project",
        project,
        "--location",
        &req.region,
        "--schedule",
        &req.schedule,
        "--time-zone",
        &req.time_zone,
        "--http-method",
        "POST",
        "--uri",
        &uri,
        "--oauth-service-account-email",
        &req.service_account,
    ])
}

/// `projects/<project>/locations/<region>/jobs/<name>`.
fn job_path(project: &str, region: &str, name: &str) -> String {
    format!("projects/{project}/locations/{region}/jobs/{name}")
}

/// `word` for a POSIX shell: unchanged when every character is in `[A-Za-z0-9_@%+=:,./^-]`,
/// otherwise in single quotes (a `'` becomes `'\''`).
fn shell_quote(word: &str) -> String {
    let plain = !word.is_empty()
        && word
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || "_@%+=:,./^-".contains(c));
    if plain {
        word.to_owned()
    } else {
        format!("'{}'", word.replace('\'', r"'\''"))
    }
}

/// The result of one finished command.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct CommandOutput {
    /// The exit code (`-1` when the process was ended by a signal).
    pub status: i32,
    /// Everything the command wrote to stdout.
    pub stdout: String,
    /// Everything the command wrote to stderr.
    pub stderr: String,
}

impl CommandOutput {
    /// An output with exit code `status`.
    pub fn new(status: i32, stdout: impl Into<String>, stderr: impl Into<String>) -> Self {
        Self {
            status,
            stdout: stdout.into(),
            stderr: stderr.into(),
        }
    }
}

/// Runs a program to completion: how [`deploy`] calls `gcloud` (replaced in tests).
pub trait CommandRunner: Send + Sync {
    /// Runs `program` with `args` and returns its exit code and output. An `Err` means the
    /// program could not be run at all (kind `NotFound` when it is not on `PATH`).
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [String],
    ) -> BoxFuture<'a, std::io::Result<CommandOutput>>;
}

/// The real [`CommandRunner`]: spawns the program with no stdin and captures stdout and stderr.
#[derive(Debug, Clone, Copy, Default)]
#[non_exhaustive]
pub struct GcloudRunner;

impl GcloudRunner {
    /// The runner.
    pub fn new() -> Self {
        Self
    }
}

impl CommandRunner for GcloudRunner {
    fn run<'a>(
        &'a self,
        program: &'a str,
        args: &'a [String],
    ) -> BoxFuture<'a, std::io::Result<CommandOutput>> {
        Box::pin(async move {
            let out = tokio::process::Command::new(program)
                .args(args)
                .stdin(Stdio::null())
                .output()
                .await?;
            Ok(CommandOutput::new(
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr),
            ))
        })
    }
}

/// Deploys `req`: checks it, finds the project and the image (building it when a repository's
/// image is missing), deploys the Cloud Run job, creates or updates its Cloud Scheduler trigger
/// and writes `image: …`, `job: …` and `trigger: …` to `stdout`. It stops at the first failure;
/// every step can be repeated, so running the same request again finishes the rest.
pub async fn deploy(
    req: &ScheduleRequest,
    runner: &dyn CommandRunner,
    stdout: &mut dyn Write,
) -> Result<(), ScheduleError> {
    req.validate()?;
    let project = match &req.project {
        Some(project) => project.clone(),
        None => {
            let out = gcloud(runner, "config get-value", &project_args()).await?;
            let project = out.stdout.trim();
            if project.is_empty() {
                return Err(ScheduleError::new(
                    "no project: pass --project or run gcloud config set project <id>",
                ));
            }
            project.to_owned()
        }
    };
    let image = match &req.image {
        ImageSource::Image(image) => image.clone(),
        ImageSource::Repository(repository) => {
            let image = image_ref(&req.region, &project, repository, VERSION);
            let describe = describe_image_args(&image, &project);
            let step = "artifacts docker images describe";
            if !exists(runner, step, &describe, IMAGE_MISSING).await? {
                build(runner, &image, &project, &req.region).await?;
            }
            image
        }
    };
    let args = deploy_args(req, &project, &image)?;
    gcloud(runner, "run jobs deploy", &args).await?;
    let describe = describe_trigger_args(req, &project);
    let create = !exists(runner, "scheduler jobs describe", &describe, &["NOT_FOUND"]).await?;
    let step = if create {
        "scheduler jobs create"
    } else {
        "scheduler jobs update"
    };
    gcloud(runner, step, &trigger_args(create, req, &project)).await?;
    let path = job_path(&project, &req.region, &req.name);
    write!(stdout, "image: {image}\njob: {path}\ntrigger: {path}\n").map_err(stdout_error)
}

/// Prints the commands [`deploy`] would run for `req` (which must name its project), as POSIX
/// shell lines: for a repository, the Dockerfile and the build for a missing image; then the job
/// deploy and the trigger create (an `update http` when the trigger exists).
pub fn dry_run(req: &ScheduleRequest, stdout: &mut dyn Write) -> Result<(), ScheduleError> {
    req.validate()?;
    let Some(project) = &req.project else {
        return Err(ScheduleError::new("--dry-run needs --project"));
    };
    let mut text = String::new();
    let image = match &req.image {
        ImageSource::Image(image) => image.clone(),
        ImageSource::Repository(repository) => {
            let image = image_ref(&req.region, project, repository, VERSION);
            text.push_str(&format!("# if {image} is missing:\n"));
            text.push_str("cat > Dockerfile <<'EOF'\n");
            text.push_str(&dockerfile(VERSION));
            text.push_str("EOF\n");
            text.push_str(&command_line(&build_args(
                ".",
                &image,
                project,
                &req.region,
            )));
            image
        }
    };
    text.push_str(&command_line(&deploy_args(req, project, &image)?));
    text.push_str("# create, or update if it exists:\n");
    text.push_str(&command_line(&trigger_args(true, req, project)));
    stdout.write_all(text.as_bytes()).map_err(stdout_error)
}

/// `gcloud <args…>` as one shell line.
fn command_line(args: &[String]) -> String {
    let mut line = "gcloud".to_owned();
    for arg in args {
        line.push(' ');
        line.push_str(&shell_quote(arg));
    }
    line.push('\n');
    line
}

fn stdout_error(e: std::io::Error) -> ScheduleError {
    ScheduleError::new(format!("writing stdout: {e}"))
}

/// Runs `gcloud <args>` and returns its output when it exits 0; `step` names the call in the
/// error.
async fn gcloud(
    runner: &dyn CommandRunner,
    step: &str,
    args: &[String],
) -> Result<CommandOutput, ScheduleError> {
    let out = spawn(runner, args).await?;
    if out.status == 0 {
        Ok(out)
    } else {
        Err(failed(step, &out))
    }
}

/// The stderr markers of a missing image: `NOT_FOUND` (a missing repository, `NOT_FOUND:
/// Requested entity was not found.`) or `Image not found` (a present repository without the
/// image, `ERROR: (gcloud.artifacts.docker.images.describe) Image not found.`).
const IMAGE_MISSING: &[&str] = &["NOT_FOUND", "Image not found"];

/// Runs a `gcloud … describe`: `true` when it exits 0, `false` when its stderr contains one of
/// `missing`, and an error for any other failure.
async fn exists(
    runner: &dyn CommandRunner,
    step: &str,
    args: &[String],
    missing: &[&str],
) -> Result<bool, ScheduleError> {
    let out = spawn(runner, args).await?;
    if out.status == 0 {
        Ok(true)
    } else if missing.iter().any(|marker| out.stderr.contains(marker)) {
        Ok(false)
    } else {
        Err(failed(step, &out))
    }
}

/// Runs `gcloud <args>`; a runner error becomes `gcloud not found on PATH` or
/// `running gcloud: <error>`.
async fn spawn(
    runner: &dyn CommandRunner,
    args: &[String],
) -> Result<CommandOutput, ScheduleError> {
    runner.run("gcloud", args).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            ScheduleError::new("gcloud not found on PATH")
        } else {
            ScheduleError::new(format!("running gcloud: {e}"))
        }
    })
}

/// `gcloud <step> failed: <the last 20 lines of stderr>` (or the exit code when stderr is
/// empty).
fn failed(step: &str, out: &CommandOutput) -> ScheduleError {
    let stderr = out.stderr.trim();
    let detail = if stderr.is_empty() {
        format!("exit status {}", out.status)
    } else {
        let lines: Vec<&str> = stderr.lines().collect();
        lines[lines.len().saturating_sub(STDERR_LINES)..].join("\n")
    };
    ScheduleError::new(format!("gcloud {step} failed: {detail}"))
}

/// Builds `image` with Cloud Build from [`dockerfile`] in a fresh temporary directory, which is
/// removed afterwards whether or not the build succeeded.
async fn build(
    runner: &dyn CommandRunner,
    image: &str,
    project: &str,
    region: &str,
) -> Result<(), ScheduleError> {
    let dir = build_dir()?;
    let result = build_in(runner, &dir, image, project, region).await;
    let _ = std::fs::remove_dir_all(&dir);
    result
}

async fn build_in(
    runner: &dyn CommandRunner,
    dir: &Path,
    image: &str,
    project: &str,
    region: &str,
) -> Result<(), ScheduleError> {
    let file = dir.join("Dockerfile");
    std::fs::write(&file, dockerfile(VERSION))
        .map_err(|e| ScheduleError::new(format!("writing {}: {e}", file.display())))?;
    let args = build_args(&dir.display().to_string(), image, project, region);
    gcloud(runner, "builds submit", &args).await.map(|_| ())
}

/// Creates `<temp dir>/gadk-eval-build-<pid>-<nanos>`, trying a later time when the name is
/// taken.
fn build_dir() -> Result<PathBuf, ScheduleError> {
    let mut tries = 0;
    loop {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_nanos());
        let dir =
            std::env::temp_dir().join(format!("gadk-eval-build-{}-{nanos}", std::process::id()));
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists && tries < 100 => tries += 1,
            Err(e) => {
                return Err(ScheduleError::new(format!(
                    "creating {}: {e}",
                    dir.display()
                )));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;
    use crate::testutil::{FakeRunner, gcloud_failed, gcloud_ok};

    fn command(words: &[&str]) -> Vec<String> {
        words.iter().map(|w| (*w).to_owned()).collect()
    }

    /// A valid request: job `guards-hourly` running `guards gs://b/guards/` from repository `tools`.
    fn request() -> ScheduleRequest {
        ScheduleRequest::new(
            "guards-hourly",
            "0 * * * *",
            "us-central1",
            "guard@my-proj.iam.gserviceaccount.com",
            ImageSource::Repository("tools".into()),
            command(&["guards", "gs://b/guards/"]),
        )
    }

    fn message(req: &ScheduleRequest) -> String {
        req.validate().unwrap_err().to_string()
    }

    #[test]
    fn new_sets_the_defaults() {
        let req = request();
        assert_eq!(req.project, None);
        assert_eq!(req.time_zone, "Etc/UTC");
        assert_eq!(req.task_timeout, None);
        assert!(req.env.is_empty() && req.secrets.is_empty());
        assert_eq!(req.validate(), Ok(()));
    }

    #[test]
    fn with_secret_defaults_the_version_to_latest() {
        let req = request()
            .with_secret("HOOK", "guards-webhook")
            .with_secret("KEY", "api-key:3");
        assert_eq!(
            req.secrets,
            vec![
                ("HOOK".to_owned(), "guards-webhook:latest".to_owned()),
                ("KEY".to_owned(), "api-key:3".to_owned()),
            ]
        );
    }

    #[test]
    fn job_names_follow_the_cloud_run_rule() {
        for name in ["a", "a1", "guards-hourly", &"a".repeat(63)] {
            let mut req = request();
            req.name = name.to_owned();
            assert_eq!(req.validate(), Ok(()), "{name}");
        }
        for name in [
            "",
            "Guards",
            "1guards",
            "guards-",
            "-guards",
            "guards_x",
            &"a".repeat(64),
        ] {
            let mut req = request();
            req.name = name.to_owned();
            assert_eq!(
                message(&req),
                format!(
                    "invalid job name \"{name}\": use 1-63 lowercase letters, digits and \
                     hyphens, starting with a letter and not ending with a hyphen"
                )
            );
        }
    }

    #[test]
    fn env_and_secret_items_are_checked() {
        assert_eq!(
            message(&request().with_env("lower", "x")),
            "invalid --env \"lower=x\": expected VAR=value"
        );
        assert_eq!(
            message(&request().with_env("MODE", "")),
            "invalid --env \"MODE=\": expected VAR=value"
        );
        assert_eq!(
            message(&request().with_secret("HOOK", ":3")),
            "invalid --secret \"HOOK=:3\": expected VAR=name[:version]"
        );
        assert_eq!(
            message(&request().with_secret("HOOK", "hook:")),
            "invalid --secret \"HOOK=hook:\": expected VAR=name[:version]"
        );
        assert_eq!(
            message(&request().with_secret("9HOOK", "hook")),
            "invalid --secret \"9HOOK=hook:latest\": expected VAR=name[:version]"
        );
        assert_eq!(
            request()
                .with_env("_MODE_2", "a=b")
                .with_secret("HOOK", "hook:2")
                .validate(),
            Ok(())
        );
    }

    #[test]
    fn a_variable_may_be_given_once() {
        assert_eq!(
            message(&request().with_env("HOOK", "x").with_secret("HOOK", "hook")),
            "duplicate variable HOOK"
        );
        assert_eq!(
            message(&request().with_env("A", "1").with_env("A", "2")),
            "duplicate variable A"
        );
    }

    #[test]
    fn only_the_four_scheduled_commands_are_accepted() {
        for word in ["monitor", "guard", "guards", "alerts"] {
            let mut req = request();
            req.command = command(&[word, "x"]);
            assert_eq!(req.validate(), Ok(()), "{word}");
        }
        let mut req = request();
        req.command = command(&["report", "gs://b/r"]);
        assert_eq!(
            message(&req),
            "cannot schedule \"report\": use monitor, guard, guards or alerts"
        );
    }

    #[test]
    fn parse_assignment_splits_at_the_first_equals_sign() {
        assert_eq!(
            parse_assignment("--env", "MODE=a=b"),
            Ok(("MODE".to_owned(), "a=b".to_owned()))
        );
        assert_eq!(
            parse_assignment("--secret", "HOOK=hook"),
            Ok(("HOOK".to_owned(), "hook".to_owned()))
        );
        assert_eq!(
            parse_assignment("--secret", "HOOK=hook:2"),
            Ok(("HOOK".to_owned(), "hook:2".to_owned()))
        );
        for (flag, raw, expected) in [
            ("--env", "MODE", "VAR=value"),
            ("--env", "MODE=", "VAR=value"),
            ("--env", "mode=x", "VAR=value"),
            ("--env", "=x", "VAR=value"),
            ("--secret", "HOOK", "VAR=name[:version]"),
            ("--secret", "HOOK=", "VAR=name[:version]"),
            ("--secret", "HOOK=:2", "VAR=name[:version]"),
            ("--secret", "HOOK=hook:", "VAR=name[:version]"),
            ("--secret", "hook=hook", "VAR=name[:version]"),
        ] {
            assert_eq!(
                parse_assignment(flag, raw).unwrap_err().to_string(),
                format!("invalid {flag} \"{raw}\": expected {expected}")
            );
        }
    }

    #[test]
    fn validate_rejects_empty_required_values() {
        let mut cases: Vec<(ScheduleRequest, &str)> = Vec::new();
        let mut req = request();
        req.schedule = String::new();
        cases.push((req, "--schedule must not be empty"));
        let mut req = request();
        req.region = String::new();
        cases.push((req, "--region must not be empty"));
        let mut req = request();
        req.service_account = String::new();
        cases.push((req, "--service-account must not be empty"));
        cases.push((
            request().with_time_zone(""),
            "--time-zone must not be empty",
        ));
        cases.push((request().with_project(""), "--project must not be empty"));
        cases.push((
            request().with_task_timeout(""),
            "--task-timeout must not be empty",
        ));
        let mut req = request();
        req.image = ImageSource::Image(String::new());
        cases.push((req, "--image must not be empty"));
        let mut req = request();
        req.image = ImageSource::Repository(String::new());
        cases.push((req, "--repository must not be empty"));
        for (req, expected) in cases {
            assert_eq!(message(&req), expected);
        }
    }

    #[test]
    fn validate_checks_that_each_list_has_a_free_delimiter() {
        let mut req = request();
        req.command = command(&["guards", "@|~#;:+%"]);
        assert_eq!(
            message(&req),
            "cannot pass --args: every delimiter character @|~#;:+% appears in its values"
        );
        assert_eq!(
            message(&request().with_env("A", "@|~#").with_env("B", ";:+%")),
            "cannot pass --set-env-vars: every delimiter character @|~#;:+% appears in its values"
        );
        assert_eq!(
            message(&request().with_secret("A", "@|~#;+%")),
            "cannot pass --set-secrets: every delimiter character @|~#;:+% appears in its values"
        );
    }

    #[test]
    fn the_dockerfile_installs_the_crate_version() {
        assert_eq!(
            dockerfile("0.5.30"),
            "FROM rust:1.95-slim-trixie AS build
RUN cargo install gadk-eval-monitor --version 0.5.30 --locked --root /out

FROM debian:trixie-slim
RUN apt-get update \\
    && apt-get install -y --no-install-recommends ca-certificates \\
    && rm -rf /var/lib/apt/lists/*
COPY --from=build /out/bin/gadk-eval /usr/local/bin/gadk-eval
ENTRYPOINT [\"gadk-eval\"]
"
        );
    }

    #[test]
    fn list_flag_picks_the_first_unused_delimiter() {
        assert_eq!(
            list_flag("--args", &command(&["a", "b"])),
            Ok("--args=^@^a@b".to_owned())
        );
        assert_eq!(
            list_flag("--args", &command(&["a@x", "b"])),
            Ok("--args=^|^a@x|b".to_owned())
        );
        assert_eq!(
            list_flag("--args", &command(&["@|~", "#;:+"])),
            Ok("--args=^%^@|~%#;:+".to_owned())
        );
        assert_eq!(
            list_flag("--set-env-vars", &command(&["@|~#", ";:+%"]))
                .unwrap_err()
                .to_string(),
            "cannot pass --set-env-vars: every delimiter character @|~#;:+% appears in its values"
        );
    }

    #[test]
    fn the_image_lives_in_the_regions_repository() {
        assert_eq!(
            image_ref("us-central1", "my-proj", "tools", "0.5.30"),
            "us-central1-docker.pkg.dev/my-proj/tools/gadk-eval:0.5.30"
        );
    }

    #[test]
    fn image_and_build_argv() {
        assert_eq!(project_args(), command(&["config", "get-value", "project"]));
        assert_eq!(
            describe_image_args("us-central1-docker.pkg.dev/p/tools/gadk-eval:1.0.0", "p"),
            command(&[
                "artifacts",
                "docker",
                "images",
                "describe",
                "us-central1-docker.pkg.dev/p/tools/gadk-eval:1.0.0",
                "--project",
                "p",
            ])
        );
        assert_eq!(
            build_args(
                "/tmp/d",
                "us-central1-docker.pkg.dev/p/tools/gadk-eval:1.0.0",
                "p",
                "us-central1"
            ),
            command(&[
                "builds",
                "submit",
                "/tmp/d",
                "--tag",
                "us-central1-docker.pkg.dev/p/tools/gadk-eval:1.0.0",
                "--project",
                "p",
                "--region",
                "us-central1",
                "--timeout",
                "3600s",
                "--machine-type",
                "e2-highcpu-8",
            ])
        );
    }

    #[test]
    fn deploy_argv_without_options_clears_env_and_secrets() {
        assert_eq!(
            deploy_args(&request(), "my-proj", "img:1").unwrap(),
            command(&[
                "run",
                "jobs",
                "deploy",
                "guards-hourly",
                "--project",
                "my-proj",
                "--region",
                "us-central1",
                "--image",
                "img:1",
                "--service-account",
                "guard@my-proj.iam.gserviceaccount.com",
                "--tasks",
                "1",
                "--max-retries",
                "0",
                "--command",
                "gadk-eval",
                "--args=^@^guards@gs://b/guards/",
                "--clear-env-vars",
                "--clear-secrets",
            ])
        );
    }

    #[test]
    fn deploy_argv_with_every_option() {
        let req = request()
            .with_task_timeout("30m")
            .with_env("MODE", "a@b")
            .with_env("LEVEL", "2")
            .with_secret("HOOK", "guards-webhook")
            .with_secret("KEY", "api-key:3");
        assert_eq!(
            deploy_args(&req, "my-proj", "img:1").unwrap(),
            command(&[
                "run",
                "jobs",
                "deploy",
                "guards-hourly",
                "--project",
                "my-proj",
                "--region",
                "us-central1",
                "--image",
                "img:1",
                "--service-account",
                "guard@my-proj.iam.gserviceaccount.com",
                "--tasks",
                "1",
                "--max-retries",
                "0",
                "--task-timeout",
                "30m",
                "--command",
                "gadk-eval",
                "--args=^@^guards@gs://b/guards/",
                "--set-env-vars=^|^MODE=a@b|LEVEL=2",
                "--set-secrets=^@^HOOK=guards-webhook:latest@KEY=api-key:3",
            ])
        );
    }

    #[test]
    fn deploy_argv_fails_when_no_delimiter_is_free() {
        let mut req = request();
        req.command = command(&["guards", "@|~#;:+%"]);
        assert_eq!(
            deploy_args(&req, "p", "img:1").unwrap_err().to_string(),
            "cannot pass --args: every delimiter character @|~#;:+% appears in its values"
        );
    }

    #[test]
    fn trigger_argv() {
        let req = request().with_time_zone("Europe/Berlin");
        assert_eq!(
            describe_trigger_args(&req, "my-proj"),
            command(&[
                "scheduler",
                "jobs",
                "describe",
                "guards-hourly",
                "--project",
                "my-proj",
                "--location",
                "us-central1",
            ])
        );
        let tail = [
            "http",
            "guards-hourly",
            "--project",
            "my-proj",
            "--location",
            "us-central1",
            "--schedule",
            "0 * * * *",
            "--time-zone",
            "Europe/Berlin",
            "--http-method",
            "POST",
            "--uri",
            "https://run.googleapis.com/v2/projects/my-proj/locations/us-central1/jobs/guards-hourly:run",
            "--oauth-service-account-email",
            "guard@my-proj.iam.gserviceaccount.com",
        ];
        let expected = |verb: &str| {
            let mut v = command(&["scheduler", "jobs", verb]);
            v.extend(command(&tail));
            v
        };
        assert_eq!(trigger_args(true, &req, "my-proj"), expected("create"));
        assert_eq!(trigger_args(false, &req, "my-proj"), expected("update"));
    }

    #[test]
    fn shell_quote_quotes_only_when_needed() {
        assert_eq!(
            shell_quote("--args=^@^guards@gs://b/x,y"),
            "--args=^@^guards@gs://b/x,y"
        );
        assert_eq!(shell_quote("0 * * * *"), "'0 * * * *'");
        assert_eq!(shell_quote("it's"), r"'it'\''s'");
        assert_eq!(shell_quote(""), "''");
        assert_eq!(shell_quote("a~b"), "'a~b'");
    }

    /// `gcloud` followed by `args`, as a recorded call.
    fn call(args: Vec<String>) -> Vec<String> {
        let mut v = vec!["gcloud".to_owned()];
        v.extend(args);
        v
    }

    const IMAGE: &str = concat!(
        "us-central1-docker.pkg.dev/my-proj/tools/gadk-eval:",
        env!("CARGO_PKG_VERSION")
    );

    async fn deployed(req: &ScheduleRequest, runner: &FakeRunner) -> Result<String, String> {
        let mut out = Vec::new();
        let result = deploy(req, runner, &mut out).await;
        let text = String::from_utf8(out).unwrap();
        result.map(|()| text).map_err(|e| e.to_string())
    }

    #[tokio::test]
    async fn a_full_run_builds_the_image_deploys_and_creates_the_trigger() {
        let req = request();
        let runner = FakeRunner::new(vec![
            gcloud_ok("my-proj\n"),
            gcloud_failed("ERROR: NOT_FOUND: Requested entity was not found."),
            gcloud_ok(""),
            gcloud_ok(""),
            gcloud_failed("ERROR: (gcloud.scheduler.jobs.describe) NOT_FOUND: Job not found."),
            gcloud_ok(""),
        ]);
        assert_eq!(
            deployed(&req, &runner).await,
            Ok(format!(
                "image: {IMAGE}\n\
                 job: projects/my-proj/locations/us-central1/jobs/guards-hourly\n\
                 trigger: projects/my-proj/locations/us-central1/jobs/guards-hourly\n"
            ))
        );
        let calls = runner.calls();
        let dir = calls[2][3].clone();
        assert_eq!(
            calls,
            vec![
                call(project_args()),
                call(describe_image_args(IMAGE, "my-proj")),
                call(build_args(&dir, IMAGE, "my-proj", "us-central1")),
                call(deploy_args(&req, "my-proj", IMAGE).unwrap()),
                call(describe_trigger_args(&req, "my-proj")),
                call(trigger_args(true, &req, "my-proj")),
            ]
        );
        let prefix = std::env::temp_dir()
            .join(format!("gadk-eval-build-{}-", std::process::id()))
            .display()
            .to_string();
        assert!(dir.starts_with(&prefix), "{dir}");
        assert_eq!(runner.dockerfile(), Some(dockerfile(VERSION)));
        assert!(!Path::new(&dir).exists());
    }

    #[tokio::test]
    async fn an_empty_gcloud_project_is_an_error() {
        let runner = FakeRunner::new(vec![gcloud_ok("\n")]);
        assert_eq!(
            deployed(&request(), &runner).await,
            Err("no project: pass --project or run gcloud config set project <id>".into())
        );
        assert_eq!(runner.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_failing_config_get_value_is_reported() {
        let runner = FakeRunner::new(vec![gcloud_failed("ERROR: no credentials\n")]);
        assert_eq!(
            deployed(&request(), &runner).await,
            Err("gcloud config get-value failed: ERROR: no credentials".into())
        );
    }

    #[tokio::test]
    async fn an_image_ref_skips_describe_and_build_and_an_existing_trigger_is_updated() {
        let mut req = request().with_project("my-proj");
        req.image = ImageSource::Image("us-docker.pkg.dev/my-proj/tools/gadk-eval:mine".into());
        let runner = FakeRunner::new(vec![gcloud_ok(""), gcloud_ok("name: x"), gcloud_ok("")]);
        let image = "us-docker.pkg.dev/my-proj/tools/gadk-eval:mine";
        assert_eq!(
            deployed(&req, &runner).await,
            Ok(format!(
                "image: {image}\n\
                 job: projects/my-proj/locations/us-central1/jobs/guards-hourly\n\
                 trigger: projects/my-proj/locations/us-central1/jobs/guards-hourly\n"
            ))
        );
        assert_eq!(
            runner.calls(),
            vec![
                call(deploy_args(&req, "my-proj", image).unwrap()),
                call(describe_trigger_args(&req, "my-proj")),
                call(trigger_args(false, &req, "my-proj")),
            ]
        );
    }

    #[tokio::test]
    async fn an_existing_repository_image_is_reused() {
        let req = request().with_project("my-proj");
        let runner = FakeRunner::new(vec![
            gcloud_ok("image_summary: …"),
            gcloud_ok(""),
            gcloud_failed("NOT_FOUND: Job not found."),
            gcloud_ok(""),
        ]);
        assert!(deployed(&req, &runner).await.is_ok());
        let calls = runner.calls();
        assert_eq!(calls[0], call(describe_image_args(IMAGE, "my-proj")));
        assert_eq!(calls[1], call(deploy_args(&req, "my-proj", IMAGE).unwrap()));
        assert_eq!(calls.len(), 4);
        assert_eq!(runner.dockerfile(), None);
    }

    #[tokio::test]
    async fn image_not_found_in_a_present_repository_builds_the_image() {
        let req = request().with_project("my-proj");
        let runner = FakeRunner::new(vec![
            gcloud_failed("ERROR: (gcloud.artifacts.docker.images.describe) Image not found.\n"),
            gcloud_ok(""),
            gcloud_ok(""),
            gcloud_failed("ERROR: (gcloud.scheduler.jobs.describe) NOT_FOUND: Job not found."),
            gcloud_ok(""),
        ]);
        assert_eq!(
            deployed(&req, &runner).await,
            Ok(format!(
                "image: {IMAGE}\n\
                 job: projects/my-proj/locations/us-central1/jobs/guards-hourly\n\
                 trigger: projects/my-proj/locations/us-central1/jobs/guards-hourly\n"
            ))
        );
        let calls = runner.calls();
        let dir = calls[1][3].clone();
        assert_eq!(
            calls,
            vec![
                call(describe_image_args(IMAGE, "my-proj")),
                call(build_args(&dir, IMAGE, "my-proj", "us-central1")),
                call(deploy_args(&req, "my-proj", IMAGE).unwrap()),
                call(describe_trigger_args(&req, "my-proj")),
                call(trigger_args(true, &req, "my-proj")),
            ]
        );
        assert_eq!(runner.dockerfile(), Some(dockerfile(VERSION)));
        assert!(!Path::new(&dir).exists());
    }

    #[tokio::test]
    async fn image_not_found_from_the_trigger_describe_is_an_error() {
        let mut req = request().with_project("my-proj");
        req.image = ImageSource::Image("img:1".into());
        let runner = FakeRunner::new(vec![
            gcloud_ok(""),
            gcloud_failed("ERROR: (gcloud.scheduler.jobs.describe) Image not found.\n"),
        ]);
        assert_eq!(
            deployed(&req, &runner).await,
            Err("gcloud scheduler jobs describe failed: \
                 ERROR: (gcloud.scheduler.jobs.describe) Image not found."
                .into())
        );
        assert_eq!(runner.calls().len(), 2);
    }

    #[tokio::test]
    async fn an_image_describe_failure_other_than_not_found_stops() {
        let runner = FakeRunner::new(vec![gcloud_failed("ERROR: PERMISSION_DENIED: denied\n")]);
        assert_eq!(
            deployed(&request().with_project("my-proj"), &runner).await,
            Err(
                "gcloud artifacts docker images describe failed: ERROR: PERMISSION_DENIED: denied"
                    .into()
            )
        );
        assert_eq!(runner.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_failed_build_removes_its_directory_and_stops() {
        let runner = FakeRunner::new(vec![
            gcloud_failed("NOT_FOUND"),
            gcloud_failed("ERROR: build step 0 failed\n"),
        ]);
        assert_eq!(
            deployed(&request().with_project("my-proj"), &runner).await,
            Err("gcloud builds submit failed: ERROR: build step 0 failed".into())
        );
        let calls = runner.calls();
        assert_eq!(calls.len(), 2);
        assert_eq!(runner.dockerfile(), Some(dockerfile(VERSION)));
        assert!(!Path::new(&calls[1][3]).exists());
    }

    #[tokio::test]
    async fn a_failed_deploy_stops_before_the_trigger_and_keeps_the_last_20_stderr_lines() {
        let stderr: String = (1..=25).map(|n| format!("line {n}\n")).collect();
        let mut req = request().with_project("my-proj");
        req.image = ImageSource::Image("img:1".into());
        let runner = FakeRunner::new(vec![gcloud_failed(&stderr)]);
        let tail: Vec<String> = (6..=25).map(|n| format!("line {n}")).collect();
        assert_eq!(
            deployed(&req, &runner).await,
            Err(format!(
                "gcloud run jobs deploy failed: {}",
                tail.join("\n")
            ))
        );
        assert_eq!(runner.calls().len(), 1);
    }

    #[tokio::test]
    async fn a_failure_with_empty_stderr_names_the_exit_status() {
        let mut req = request().with_project("my-proj");
        req.image = ImageSource::Image("img:1".into());
        let runner = FakeRunner::new(vec![Ok(CommandOutput::new(3, "", "  \n"))]);
        assert_eq!(
            deployed(&req, &runner).await,
            Err("gcloud run jobs deploy failed: exit status 3".into())
        );
    }

    #[tokio::test]
    async fn a_trigger_describe_failure_other_than_not_found_stops() {
        let mut req = request().with_project("my-proj");
        req.image = ImageSource::Image("img:1".into());
        let runner = FakeRunner::new(vec![gcloud_ok(""), gcloud_failed("PERMISSION_DENIED")]);
        assert_eq!(
            deployed(&req, &runner).await,
            Err("gcloud scheduler jobs describe failed: PERMISSION_DENIED".into())
        );
        assert_eq!(runner.calls().len(), 2);
    }

    #[tokio::test]
    async fn trigger_create_and_update_failures_name_their_step() {
        let mut req = request().with_project("my-proj");
        req.image = ImageSource::Image("img:1".into());
        let runner = FakeRunner::new(vec![
            gcloud_ok(""),
            gcloud_failed("NOT_FOUND"),
            gcloud_failed("bad schedule"),
        ]);
        assert_eq!(
            deployed(&req, &runner).await,
            Err("gcloud scheduler jobs create failed: bad schedule".into())
        );
        let runner = FakeRunner::new(vec![
            gcloud_ok(""),
            gcloud_ok(""),
            gcloud_failed("bad schedule"),
        ]);
        assert_eq!(
            deployed(&req, &runner).await,
            Err("gcloud scheduler jobs update failed: bad schedule".into())
        );
    }

    #[tokio::test]
    async fn runner_errors_become_messages() {
        let runner = FakeRunner::new(vec![Err(ErrorKind::NotFound.into())]);
        assert_eq!(
            deployed(&request(), &runner).await,
            Err("gcloud not found on PATH".into())
        );
        let runner = FakeRunner::new(vec![Err(std::io::Error::new(
            ErrorKind::PermissionDenied,
            "denied",
        ))]);
        assert_eq!(
            deployed(&request(), &runner).await,
            Err("running gcloud: denied".into())
        );
    }

    #[tokio::test]
    async fn deploy_validates_before_any_call() {
        let mut req = request();
        req.name = "Bad".into();
        let runner = FakeRunner::new(vec![]);
        assert!(
            deployed(&req, &runner)
                .await
                .unwrap_err()
                .starts_with("invalid job name")
        );
        assert!(runner.calls().is_empty());
    }

    // The one deliberate exception to "unit tests never spawn a process": spec acceptance R10
    // asks for it, and it only tries to start a program that does not exist, so nothing runs
    // and nothing touches the network.
    #[tokio::test]
    async fn the_gcloud_runner_reports_a_missing_program_as_not_found() {
        let err = GcloudRunner::new()
            .run("gadk-eval-test-no-such-program", &[])
            .await
            .unwrap_err();
        assert_eq!(err.kind(), ErrorKind::NotFound);
    }

    fn dry(req: &ScheduleRequest) -> Result<String, String> {
        let mut out = Vec::new();
        let result = dry_run(req, &mut out);
        let text = String::from_utf8(out).unwrap();
        result.map(|()| text).map_err(|e| e.to_string())
    }

    #[test]
    fn dry_run_with_a_repository_prints_the_build_deploy_and_trigger() {
        let mut req = request()
            .with_project("my-proj")
            .with_secret("GUARDS_WEBHOOK", "guards-webhook");
        req.command = command(&["guards", "gs://b/guards/", "--notify", "env:GUARDS_WEBHOOK"]);
        assert_eq!(
            dry(&req),
            Ok(format!(
                "# if {IMAGE} is missing:\n\
                 cat > Dockerfile <<'EOF'\n\
                 {dockerfile}\
                 EOF\n\
                 gcloud builds submit . --tag {IMAGE} --project my-proj --region us-central1 \
                 --timeout 3600s --machine-type e2-highcpu-8\n\
                 gcloud run jobs deploy guards-hourly --project my-proj --region us-central1 \
                 --image {IMAGE} --service-account guard@my-proj.iam.gserviceaccount.com \
                 --tasks 1 --max-retries 0 --command gadk-eval \
                 --args=^@^guards@gs://b/guards/@--notify@env:GUARDS_WEBHOOK --clear-env-vars \
                 --set-secrets=^@^GUARDS_WEBHOOK=guards-webhook:latest\n\
                 # create, or update if it exists:\n\
                 gcloud scheduler jobs create http guards-hourly --project my-proj \
                 --location us-central1 --schedule '0 * * * *' --time-zone Etc/UTC \
                 --http-method POST \
                 --uri https://run.googleapis.com/v2/projects/my-proj/locations/us-central1/jobs/guards-hourly:run \
                 --oauth-service-account-email guard@my-proj.iam.gserviceaccount.com\n",
                dockerfile = dockerfile(VERSION),
            ))
        );
    }

    #[test]
    fn dry_run_with_an_image_prints_the_deploy_and_trigger() {
        let mut req = request()
            .with_project("my-proj")
            .with_env("MODE", "a b")
            .with_task_timeout("30m");
        req.image = ImageSource::Image("us-docker.pkg.dev/my-proj/tools/gadk-eval:mine".into());
        assert_eq!(
            dry(&req),
            Ok("gcloud run jobs deploy guards-hourly --project my-proj --region us-central1 \
                --image us-docker.pkg.dev/my-proj/tools/gadk-eval:mine \
                --service-account guard@my-proj.iam.gserviceaccount.com --tasks 1 \
                --max-retries 0 --task-timeout 30m --command gadk-eval \
                --args=^@^guards@gs://b/guards/ '--set-env-vars=^@^MODE=a b' --clear-secrets\n\
                # create, or update if it exists:\n\
                gcloud scheduler jobs create http guards-hourly --project my-proj \
                --location us-central1 --schedule '0 * * * *' --time-zone Etc/UTC \
                --http-method POST \
                --uri https://run.googleapis.com/v2/projects/my-proj/locations/us-central1/jobs/guards-hourly:run \
                --oauth-service-account-email guard@my-proj.iam.gserviceaccount.com\n"
                .to_owned())
        );
    }

    #[test]
    fn dry_run_needs_a_project_and_a_valid_request() {
        assert_eq!(dry(&request()), Err("--dry-run needs --project".into()));
        let mut req = request().with_project("p");
        req.command = command(&["export"]);
        assert_eq!(
            dry(&req),
            Err("cannot schedule \"export\": use monitor, guard, guards or alerts".into())
        );
    }
}
