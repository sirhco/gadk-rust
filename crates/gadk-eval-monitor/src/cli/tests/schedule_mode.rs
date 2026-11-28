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

//! `schedule`: parsing, the checks before any `gcloud` call, and a deploy through a scripted
//! runner.

use crate::schedule::CommandRunner;
use crate::testutil::{FakeRunner, gcloud_failed, gcloud_ok};

use super::*;

/// Backends with no transcript source or judge, running commands with `runner`.
struct Scheduling(Arc<FakeRunner>);

impl Scheduling {
    fn new(replies: Vec<std::io::Result<crate::schedule::CommandOutput>>) -> Self {
        Self(Arc::new(FakeRunner::new(replies)))
    }

    fn calls(&self) -> Vec<Vec<String>> {
        self.0.calls()
    }
}

#[async_trait::async_trait]
impl Backends for Scheduling {
    fn source(&self, _spec: &SourceSpec) -> Result<Arc<dyn TranscriptSource>, MonitorError> {
        Err(MonitorError::Source("no source".into()))
    }

    async fn judge(&self, _spec: &JudgeSpec) -> Result<Arc<dyn Llm>, MonitorError> {
        Err(MonitorError::Judge("no judge".into()))
    }

    fn command_runner(&self) -> Option<Arc<dyn CommandRunner>> {
        Some(self.0.clone())
    }
}

/// `schedule guards-hourly` with the required flags, `extra` flags, then `-- command…`.
fn schedule_args<'a>(extra: &[&'a str], command: &[&'a str]) -> Vec<&'a str> {
    let mut args = vec![
        "schedule",
        "guards-hourly",
        "--schedule",
        "0 * * * *",
        "--region",
        "us-central1",
        "--service-account",
        "guard@my-proj.iam.gserviceaccount.com",
    ];
    args.extend_from_slice(extra);
    args.push("--");
    args.extend_from_slice(command);
    args
}

const GUARDS: [&str; 2] = ["guards", "gs://my-bucket/guards/"];

#[tokio::test]
async fn the_top_level_help_lists_schedule() {
    let (code, out, _) = cli_run(&["--help"], &Fake::new(vec![])).await;
    assert_eq!(code, 0);
    assert!(
        out.lines().any(|l| l.trim_start().starts_with("schedule ")),
        "{out}"
    );
}

#[tokio::test]
async fn every_flag_reaches_the_gcloud_calls() {
    let backends = Scheduling::new(vec![
        gcloud_ok("image_summary: …"),
        gcloud_ok(""),
        gcloud_failed("ERROR: (gcloud.scheduler.jobs.describe) NOT_FOUND: Job not found."),
        gcloud_ok(""),
    ]);
    let args = schedule_args(
        &[
            "--project",
            "my-proj",
            "--repository",
            "tools",
            "--time-zone",
            "Europe/Berlin",
            "--task-timeout",
            "30m",
            "--secret",
            "GUARDS_WEBHOOK=guards-webhook",
            "--env",
            "MODE=strict",
        ],
        &[
            "guards",
            "gs://my-bucket/guards/",
            "--notify",
            "env:GUARDS_WEBHOOK",
        ],
    );
    let (code, out, err) = cli_run(&args, &backends).await;
    let image = format!(
        "us-central1-docker.pkg.dev/my-proj/tools/gadk-eval:{}",
        env!("CARGO_PKG_VERSION")
    );
    assert_eq!((code, err.as_str()), (0, ""));
    assert_eq!(
        out,
        format!(
            "image: {image}\n\
             job: projects/my-proj/locations/us-central1/jobs/guards-hourly\n\
             trigger: projects/my-proj/locations/us-central1/jobs/guards-hourly\n"
        )
    );
    let calls = backends.calls();
    let verbs: Vec<String> = calls.iter().map(|c| c[1..4].join(" ")).collect();
    assert_eq!(
        verbs,
        [
            "artifacts docker images",
            "run jobs deploy",
            "scheduler jobs describe",
            "scheduler jobs create"
        ]
    );
    let deploy = &calls[1];
    for word in [
        "--task-timeout",
        "30m",
        "--args=^@^guards@gs://my-bucket/guards/@--notify@env:GUARDS_WEBHOOK",
        "--set-env-vars=^@^MODE=strict",
        "--set-secrets=^@^GUARDS_WEBHOOK=guards-webhook:latest",
    ] {
        assert!(deploy.iter().any(|w| w == word), "{word} in {deploy:?}");
    }
    let create = &calls[3];
    assert!(
        create
            .windows(2)
            .any(|w| w == ["--time-zone", "Europe/Berlin"])
    );
    assert!(create.windows(2).any(|w| w == ["--schedule", "0 * * * *"]));
}

#[tokio::test]
async fn a_dry_run_needs_no_command_runner() {
    let args = schedule_args(
        &["--project", "my-proj", "--image", "img:1", "--dry-run"],
        &GUARDS,
    );
    let (code, out, err) = cli_run(&args, &Fake::new(vec![])).await;
    assert_eq!((code, err.as_str()), (0, ""));
    assert!(
        out.starts_with("gcloud run jobs deploy guards-hourly --project my-proj"),
        "{out}"
    );
    assert!(out.contains(" --time-zone Etc/UTC "), "{out}");
}

#[tokio::test]
async fn missing_required_arguments_are_usage_errors() {
    let full = schedule_args(&["--image", "img:1"], &GUARDS);
    for (drop, named) in [
        ("--schedule", "--schedule <cron>"),
        ("--region", "--region <region>"),
        ("--service-account", "--service-account <email>"),
    ] {
        let i = full.iter().position(|a| *a == drop).unwrap();
        let mut args = full.clone();
        args.drain(i..i + 2);
        let backends = Scheduling::new(vec![]);
        let (code, out, err) = cli_run(&args, &backends).await;
        assert_eq!((code, out.as_str()), (2, ""));
        assert!(
            err.starts_with("error: the following required arguments were not provided:"),
            "{err}"
        );
        assert!(err.contains(named), "{named} in {err}");
        assert!(backends.calls().is_empty());
    }
    let mut args = full.clone();
    args.truncate(args.len() - 3);
    let (code, _, err) = cli_run(&args, &Scheduling::new(vec![])).await;
    assert_eq!(code, 2);
    assert!(err.contains("-- <command>..."), "{err}");
}

#[tokio::test]
async fn each_check_fails_before_any_gcloud_call() {
    let image = ["--image", "img:1"];
    let cases: Vec<(Vec<&str>, &str)> = vec![
        (
            {
                let mut a = schedule_args(&image, &GUARDS);
                a[1] = "Guards-Hourly";
                a
            },
            "invalid job name \"Guards-Hourly\": use 1-63 lowercase letters, digits and hyphens, \
             starting with a letter and not ending with a hyphen",
        ),
        (
            schedule_args(&[], &GUARDS),
            "give exactly one of --image and --repository",
        ),
        (
            schedule_args(&["--image", "img:1", "--repository", "tools"], &GUARDS),
            "give exactly one of --image and --repository",
        ),
        (
            schedule_args(&["--image", "img:1", "--secret", "HOOK"], &GUARDS),
            "invalid --secret \"HOOK\": expected VAR=name[:version]",
        ),
        (
            schedule_args(&["--image", "img:1", "--secret", "HOOK=hook:"], &GUARDS),
            "invalid --secret \"HOOK=hook:\": expected VAR=name[:version]",
        ),
        (
            schedule_args(&["--image", "img:1", "--env", "mode=x"], &GUARDS),
            "invalid --env \"mode=x\": expected VAR=value",
        ),
        (
            schedule_args(&["--image", "img:1", "--env", "MODE="], &GUARDS),
            "invalid --env \"MODE=\": expected VAR=value",
        ),
        (
            schedule_args(
                &[
                    "--image",
                    "img:1",
                    "--env",
                    "HOOK=x",
                    "--secret",
                    "HOOK=hook",
                ],
                &GUARDS,
            ),
            "duplicate variable HOOK",
        ),
        (
            schedule_args(&image, &["report", "gs://my-bucket/monitors"]),
            "cannot schedule \"report\": use monitor, guard, guards or alerts",
        ),
        (
            schedule_args(&image, &["guards", "gs://my-bucket/guards/", "--bogus"]),
            "invalid command: unexpected argument '--bogus' found",
        ),
        (
            schedule_args(&image, &["guards"]),
            "invalid command: the following required arguments were not provided:",
        ),
        (
            schedule_args(&image, &["guards", "--help"]),
            "invalid command: help cannot be scheduled",
        ),
    ];
    for (args, message) in cases {
        let backends = Scheduling::new(vec![]);
        let (code, out, err) = cli_run(&args, &backends).await;
        assert_eq!(
            (code, out.as_str(), err.as_str()),
            (2, "", format!("gadk-eval: schedule: {message}\n").as_str()),
            "{args:?}"
        );
        assert!(backends.calls().is_empty(), "{args:?}");
    }
}

#[tokio::test]
async fn an_empty_region_fails_before_any_gcloud_call() {
    let mut args = schedule_args(&["--image", "img:1"], &GUARDS);
    args[5] = "";
    let backends = Scheduling::new(vec![]);
    let (code, out, err) = cli_run(&args, &backends).await;
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (2, "", "gadk-eval: schedule: --region must not be empty\n")
    );
    assert!(backends.calls().is_empty());
}

#[tokio::test]
async fn backends_without_a_command_runner_refuse_to_deploy() {
    let args = schedule_args(&["--image", "img:1"], &GUARDS);
    let (code, out, err) = cli_run(&args, &Fake::new(vec![])).await;
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (
            2,
            "",
            "gadk-eval: schedule: not supported by these backends\n"
        )
    );
}

#[tokio::test]
async fn a_gcloud_failure_is_printed_and_exits_2() {
    let backends = Scheduling::new(vec![gcloud_failed("ERROR: boom\n")]);
    let args = schedule_args(&["--project", "my-proj", "--image", "img:1"], &GUARDS);
    let (code, out, err) = cli_run(&args, &backends).await;
    assert_eq!(
        (code, out.as_str(), err.as_str()),
        (
            2,
            "",
            "gadk-eval: schedule: gcloud run jobs deploy failed: ERROR: boom\n"
        )
    );
    assert_eq!(backends.calls().len(), 1);
}
