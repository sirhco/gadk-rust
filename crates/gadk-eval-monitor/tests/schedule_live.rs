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
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

//! Live test: `gadk-eval schedule` deploys a real Cloud Run job and Cloud Scheduler trigger.
//!
//! ```sh
//! GADK_EVAL_MONITOR_LIVE_SCHEDULE_PROJECT=<project> \
//! GADK_EVAL_MONITOR_LIVE_SCHEDULE_REGION=us-central1 \
//! GADK_EVAL_MONITOR_LIVE_SCHEDULE_REPOSITORY=<repository> \
//! GADK_EVAL_MONITOR_LIVE_SCHEDULE_SERVICE_ACCOUNT=<email> \
//! GADK_EVAL_MONITOR_LIVE_SCHEDULE_SPEC=gs://<bucket>/<alert spec>.yaml \
//!   cargo test -p gadk-eval-monitor --test schedule_live -- --ignored --nocapture
//! ```
//!
//! It deploys the job `gadk-live-<unix seconds>` running `alerts <SPEC>` with `--repository`
//! and no `--env` or `--secret` (the create path, with `--clear-env-vars` and
//! `--clear-secrets`), on a once-a-year schedule, runs the job once with
//! `gcloud run jobs execute --wait` and expects it to succeed, deploys again (the update path)
//! and expects the same three lines, then deletes the trigger, the job and the image, also when
//! a step failed.
//!
//! The image is built from this crate's version on crates.io, so the version must be published
//! (a workspace bumped ahead of its release cannot build it). The first run builds it with Cloud
//! Build, which takes several minutes.
//!
//! Setup, once per project (all calls use `gcloud`'s account, not Application Default
//! Credentials):
//!
//! 1. Enable the APIs: `gcloud services enable run.googleapis.com cloudscheduler.googleapis.com
//!    cloudbuild.googleapis.com artifactregistry.googleapis.com --project <project>`.
//! 2. Create a dedicated test Docker repository: `gcloud artifacts repositories create
//!    <repository> --repository-format docker --location <region> --project <project>`. Do not
//!    reuse a repository real jobs are scheduled from: the test deletes
//!    `gadk-eval:<crate version>` from it during cleanup, which would break any real job using
//!    that image, and an image already present there means the build path is skipped.
//! 3. Create the job's service account (`gcloud iam service-accounts create <name> --project
//!    <project>`) and give it what `alerts` needs for the spec: BigQuery Data Viewer on the
//!    spec's dataset, BigQuery Job User on the project, and Storage Object Viewer on the spec's
//!    bucket. After the first `schedule`, grant it Cloud Run Invoker on the job (`gcloud run jobs
//!    add-iam-policy-binding <name> --member serviceAccount:<email> --role roles/run.invoker`) so
//!    the trigger can start it; the test itself runs the job with `gcloud run jobs execute`, which
//!    uses `gcloud`'s account.
//! 4. Give the service account Cloud Build runs as (in new projects the Compute Engine default
//!    service account) Artifact Registry Writer on the repository, unless it already has a broader
//!    role such as Editor.
//! 5. Give `gcloud`'s account Cloud Run Admin, Cloud Scheduler Admin, Cloud Build Editor,
//!    Artifact Registry Writer on the repository, Storage Object Creator on the
//!    `<project>_cloudbuild` bucket, and Service Account User on the job's service account.
//! 6. Upload an alert spec whose rules do not fire (so `alerts` exits 0) to `<SPEC>`.

use std::process::Command;

use gadk_eval_monitor::cli::{CloudBackends, run};

/// The value of `GADK_EVAL_MONITOR_LIVE_SCHEDULE_<name>`.
fn var(name: &str) -> String {
    let key = format!("GADK_EVAL_MONITOR_LIVE_SCHEDULE_{name}");
    std::env::var(&key).unwrap_or_else(|_| panic!("set {key}"))
}

/// Runs `gadk-eval <args>` with the real backends: its stdout on exit 0.
async fn gadk_eval(args: &[String]) -> Result<String, String> {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let mut argv = vec!["gadk-eval".to_owned()];
    argv.extend_from_slice(args);
    let code = run(argv, &CloudBackends, &mut out, &mut err).await;
    let out = String::from_utf8_lossy(&out).into_owned();
    if code == 0 {
        Ok(out)
    } else {
        Err(format!(
            "gadk-eval exited {code}: {}{out}",
            String::from_utf8_lossy(&err)
        ))
    }
}

/// Runs `gcloud <args>`: its stdout on exit 0.
fn gcloud(args: &[&str]) -> Result<String, String> {
    let out = Command::new("gcloud")
        .args(args)
        .output()
        .map_err(|e| format!("running gcloud: {e}"))?;
    if out.status.success() {
        Ok(String::from_utf8_lossy(&out.stdout).into_owned())
    } else {
        Err(format!(
            "gcloud {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr)
        ))
    }
}

#[tokio::test]
#[ignore = "needs GADK_EVAL_MONITOR_LIVE_SCHEDULE_* and gcloud; deploys a Cloud Run job"]
async fn live_schedule() {
    let project = var("PROJECT");
    let region = var("REGION");
    let repository = var("REPOSITORY");
    let service_account = var("SERVICE_ACCOUNT");
    let spec = var("SPEC");
    let secs = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let name = format!("gadk-live-{secs}");
    let image = format!(
        "{region}-docker.pkg.dev/{project}/{repository}/gadk-eval:{}",
        env!("CARGO_PKG_VERSION")
    );
    let args: Vec<String> = [
        "schedule",
        &name,
        "--schedule",
        "0 0 1 1 *",
        "--region",
        &region,
        "--service-account",
        &service_account,
        "--project",
        &project,
        "--repository",
        &repository,
        "--",
        "alerts",
        &spec,
    ]
    .iter()
    .map(|a| (*a).to_owned())
    .collect();
    let path = format!("projects/{project}/locations/{region}/jobs/{name}");
    let expected = format!("image: {image}\njob: {path}\ntrigger: {path}\n");

    let outcome = async {
        let first = gadk_eval(&args).await?;
        print!("first deploy:\n{first}");
        if first != expected {
            return Err(format!(
                "first deploy printed {first:?}, expected {expected:?}"
            ));
        }
        gcloud(&[
            "run",
            "jobs",
            "execute",
            &name,
            "--project",
            &project,
            "--region",
            &region,
            "--wait",
        ])?;
        println!("job {name} ran");
        let second = gadk_eval(&args).await?;
        print!("second deploy:\n{second}");
        if second != expected {
            return Err(format!(
                "second deploy printed {second:?}, expected {expected:?}"
            ));
        }
        Ok(())
    }
    .await;

    let cleanup = [
        gcloud(&[
            "scheduler",
            "jobs",
            "delete",
            &name,
            "--project",
            &project,
            "--location",
            &region,
            "--quiet",
        ]),
        gcloud(&[
            "run",
            "jobs",
            "delete",
            &name,
            "--project",
            &project,
            "--region",
            &region,
            "--quiet",
        ]),
        gcloud(&[
            "artifacts",
            "docker",
            "images",
            "delete",
            &image,
            "--project",
            &project,
            "--delete-tags",
            "--quiet",
        ]),
    ];
    for result in &cleanup {
        if let Err(e) = result {
            eprintln!("cleanup: {e}");
        }
    }
    outcome.unwrap();
    assert!(
        cleanup.iter().all(Result::is_ok),
        "cleanup left something behind"
    );
}
