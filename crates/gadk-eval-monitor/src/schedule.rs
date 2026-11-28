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
//! ([`ImageSource`]) and the command it runs. [`ScheduleRequest::validate`] checks it, and
//! [`dockerfile`] and [`list_flag`] build the pieces of the `gcloud` calls.

// The builders are used by the `gcloud` steps added next; until then only the tests call them.
#![cfg_attr(not(test), allow(dead_code))]

use std::collections::HashSet;

/// The commands `schedule` can deploy.
const SCHEDULABLE: [&str; 4] = ["monitor", "guard", "guards", "alerts"];

/// The candidate list delimiters of [`list_flag`], in the order they are tried.
const DELIMITERS: &str = "@|~#;:+%";

/// The default Cloud Scheduler time zone.
pub const DEFAULT_TIME_ZONE: &str = "Etc/UTC";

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

    /// Checks the job name, every environment variable and secret, that no variable is given
    /// twice, that the command is `monitor`, `guard`, `guards` or `alerts`, and that the command,
    /// the environment variables and the secrets can each be passed as one `gcloud` list flag
    /// ([`list_flag`]). It does not parse the command's own flags.
    pub fn validate(&self) -> Result<(), ScheduleError> {
        check_name(&self.name)?;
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

#[cfg(test)]
mod tests {
    use super::*;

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
}
