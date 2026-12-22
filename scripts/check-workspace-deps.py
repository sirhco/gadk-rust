#!/usr/bin/env python3
# Copyright 2026 Chris Olson — Apache-2.0 (see LICENSE)
"""R1: workspace dependency hygiene and the allowed gadk-* dependency edges.

- Every member dependency entry is `{ workspace = true [, optional/features] }` (a self
  path dev-dependency `{ path = ".", features = [...] }` is allowed).
- Package metadata is inherited (except LICENSE_OVERRIDES' `license`).
- Normal gadk-* dependencies of each crate equal ALLOWED[crate] exactly; OPTIONAL edges are
  `optional = true`.
- A gadk-* dev-dependency is the crate itself or a crate that does not (transitively, via
  ALLOWED) depend on it, and never `gadk`.
- Only `gadk`, `gadk-tools`, (5a) `gadk-server`, (5b) `gadk-a2a`, (6) `gadk-launcher`, (6c-2)
  `gadk-configurable` and `gadk-prompts` may depend on `gadk-engine`, and only `gadk` may dev-depend on
  `gadk-tools` (2a: gadk-tools builds on the engine's public API; its tests use the engine's
  `testutil` feature; 6c-2: `gadk-configurable` has a normal `gadk-tools` edge).
- 2b: `gadk-auth` depends on exactly `gadk-agent`, `gadk-platform` and (for the `toolauth`
  consent types) `gadk-session` (never `gadk-engine` or `gadk-tools`), and only the façade (and,
  from 2c, `gadk-mcp`) depends on it; `gadk-tools` stays free of `gadk-auth` because `toolauth`
  is a pure data model.
- 2c: `gadk-mcp` depends on exactly `gadk-agent`, `gadk-auth`, `gadk-genai` and `gadk-platform`
  (never `gadk-engine` or `gadk-tools`), and only the façade (and, from 5c, `gadk-agentregistry`;
  from 6c-2, `gadk-configurable`) depends on it; `gadk-gemini`
  depends on `gadk-platform` for the shared tracking header.
- redact: `gadk-model` depends on exactly `gadk-genai` and `gadk-platform` (whose `redact` takes the
  credentials of a request out of an error body).
- 3a: `gadk-anthropic` depends on exactly `gadk-genai`, `gadk-model` and `gadk-platform` (the
  shared SSE parser lives in `gadk-model`, the injectable environment in `gadk-platform`), and
  only the façade depends on it (feature `anthropic`).
- 3b: `gadk-openai` depends on exactly `gadk-genai`, `gadk-model` and `gadk-platform`, and only
  the façade depends on it (feature `openai`), normal or dev.
- 4a: `gadk-session-database` depends on exactly `gadk-session`, `gadk-model` and `gadk-platform`;
  only the façade depends on it (feature `database`), and `gadk-engine` may dev-depend on it (its
  compaction parity test).
- 4b: `gadk-artifact-gcs` depends on exactly `gadk-artifact`, `gadk-genai`, `gadk-model` and
  `gadk-platform`, and only the façade depends on it (feature `gcs`); `gadk-model`'s `gcp-auth`
  feature adds no gadk-* edge.
- 4c: `gadk-vertexai` depends on exactly `gadk-session`, `gadk-memory`, `gadk-genai`, `gadk-model`
  and `gadk-platform` (and, from 8b, `gadk-tools` and `gadk-agent`: the Example Store provider
  implements `gadk_tools::example::Provider`; and `gadk-artifact`: the code-execution sandbox
  stores its files as artifacts), and only the façade (and, from 6b, `gadk-cli`)
  depends on it (feature `vertexai`).
- 5a: `gadk-server` depends on exactly `gadk-agent`, `gadk-engine`, `gadk-session`, `gadk-memory`,
  `gadk-artifact`, `gadk-genai`, `gadk-model` and `gadk-platform`; it is the third crate that may
  depend on `gadk-engine`, and only the façade (and, from 6b, `gadk-cli`) depends on it (feature
  `server`).
- 5b: `gadk-a2a` depends on exactly `gadk-agent`, `gadk-engine`, `gadk-session`, `gadk-genai`,
  `gadk-model`, `gadk-auth`, `gadk-platform` and, optionally (its `gadk-server` feature, for the
  authn `Caller`), `gadk-server`; it is the fourth crate that may depend on `gadk-engine`, the
  second (after `gadk-mcp`) besides the façade that depends on `gadk-auth`, and only the façade
  depends on it (feature `a2a`).
- 6: `gadk-launcher` depends on exactly `gadk-agent`, `gadk-engine`, `gadk-session`,
  `gadk-artifact`, `gadk-memory`, `gadk-genai`, `gadk-model` (Go JSON for the console's HITL
  prompts), `gadk-platform` and, optionally, `gadk-server`
  (feature `web`) and `gadk-a2a` (feature `a2a`); it is the fifth crate that may depend on
  `gadk-engine`, and only the façade (and, from 6c-2, `gadk-configurable`) depends on it
  (feature `launcher`). `gadk-genai` depends on
  `gadk-platform` for the Go duration port.
- 5c: `gadk-agentregistry` depends on exactly `gadk-agent`, `gadk-auth`, `gadk-platform` and,
  optionally, `gadk-a2a` (feature `a2a`, client only) and `gadk-mcp` (feature `mcp`); it may
  dev-depend on `gadk-engine` (the remote-agent e2e port), and only the façade depends on it
  (feature `agentregistry`).
- 7a: `gadk-telemetry` depends on exactly `gadk-engine` (the D6 decoder), `gadk-model` (ADC) and
  `gadk-platform` (the injected environment); it is the seventh crate that may depend on
  `gadk-engine`, and it may dev-depend on `gadk-server` (the shared-ID test with the debug
  layer). `gadk-launcher` depends on it (required: Go's launcher always links telemetry) and the
  façade optionally (feature `telemetry`).
- 6b: `gadk-cli` (the `gadk` deploy binary) depends on exactly `gadk-platform`, `gadk-vertexai`
  (the Reasoning Engine client), `gadk-server` (feature `agentengine`, the class methods) and
  `gadk-model` (Go JSON); nothing depends on it. It has no direct `gadk-engine` edge.
- 6c-1: `gadk-goyaml` depends on exactly `gadk-platform`; only `gadk-configurable` (6c-2) depends
  on it. Its
  `package.license` is `Apache-2.0 AND MIT` (LICENSE_OVERRIDES: the yaml.v3 port keeps
  libyaml's MIT license for the libyaml-derived files) instead of the inherited one.
- 6c-2: `gadk-configurable` (ADK-Go's `internal/configurable`, its conformance plugins and the
  `adkcli` binary, both behind its `conformance` feature) depends on exactly `gadk-agent`, `gadk-engine`,
  `gadk-genai`, `gadk-model`, `gadk-gemini`, `gadk-goyaml`, `gadk-launcher`, `gadk-mcp`,
  `gadk-platform`, `gadk-session` and `gadk-tools`; it is the eighth crate that may depend on
  `gadk-engine` (its tests use the engine's `testutil` feature). Only the façade depends on it (feature
  `configurable`), and its `gadk-launcher` edge is optional.
- 7b-1: `gadk-agentanalytics` (ADK-Go's `plugin/agentanalytics` foundations) depends on exactly
  `gadk-genai`, `gadk-model` (REST transport, `gcp-auth`), `gadk-platform` and `gadk-session`
  (the `user:` / `app:` / `temp:` key prefixes); it never depends on `gadk-engine`, and only the
  façade depends on it, optionally (feature `agentanalytics`).
- prompts: `gadk-prompts` depends on exactly `gadk-agent`, `gadk-engine` (the tenth crate that
  may depend on `gadk-engine`) and `gadk-platform` (timestamp text); `gadk-prompts-firestore` on
  exactly `gadk-prompts`, `gadk-firestore` (the shared Firestore REST client), `gadk-model` and
  `gadk-platform`; `gadk-prompts-cli` on `gadk-platform`, `gadk-prompts` and, optionally
  (feature `firestore`), `gadk-prompts-firestore`. The façade depends on `gadk-prompts` and
  `gadk-prompts-firestore` optionally (features `prompts`, `prompts-firestore`); nothing depends
  on `gadk-prompts-cli` except `gadk-console` (B2) and `gadk-eval-monitor` (its `experiment`
  command opens prompt stores), and nothing depends on `gadk-console`.
- firestore: `gadk-firestore` (the Firestore REST client, its configuration, transactions and the
  `test-util` fake) depends on exactly `gadk-model` (REST transport, `gcp-auth`) and
  `gadk-platform`; `gadk-prompts-firestore` and `gadk-session-firestore` depend on it.
- session-firestore: `gadk-session-firestore` (the Firestore session service) depends on exactly
  `gadk-session`, `gadk-firestore`, `gadk-model` and `gadk-platform`; only the façade depends on
  it, optionally (feature `session-firestore`).
- eval: `gadk-eval` depends on exactly `gadk-agent`, `gadk-engine`, `gadk-genai`, `gadk-model`,
  `gadk-platform`, `gadk-prompts` and `gadk-session` (the eleventh crate that may depend on
  `gadk-engine`) and, optionally (feature `decide`, its `DecideJudge`), `gadk-decide`; the
  façade depends on it optionally (feature `eval`), and `gadk-console` (its Evals pages)
  depends on it.
- guard: `gadk-guard` (rollout guards: specs, checks, verdicts, the `GuardSource` trait, price
  tables, and the spec types and run scoring shared with the eval monitors) depends on exactly
  `gadk-eval`, `gadk-model`, `gadk-platform` (timestamp text) and `gadk-prompts`;
  `gadk-eval-monitor` depends on it (it re-exports the guard at its old paths), and the façade
  depends on it optionally (feature `guard`).
- eval-monitor: `gadk-eval-monitor` (production eval monitors, experiments and the `gadk-eval`
  binary) depends on exactly `gadk-agent` (the agent type of `run_experiment`'s build closure),
  `gadk-cloudtrace` (the Cloud Trace transcript source), `gadk-decide` (the sampling backend of
  `--judge-backend decide`), `gadk-engine` (the `experiment`
  command's `LlmAgent`s; the thirteenth crate that may depend on `gadk-engine`), `gadk-eval`,
  `gadk-gemini` (the Vertex AI judge and agent models), `gadk-guard` (the rollout guard it
  re-exports), `gadk-model` (HTTP seam, `gcp-auth`),
  `gadk-platform`, `gadk-prompts` (prompt versions as agent instructions) and
  `gadk-prompts-cli` (prompt store URLs); only `gadk-analytics` (the price tables of its costs) and
  `gadk-console` (its Evals pages) depend on it.
- experiments: no crate dev-depends on `gadk-engine` without being in ENGINE_DEPENDENTS or
  ENGINE_DEV_DEPENDENTS (only `gadk-decide`, whose agent tests run on the engine).
- cloudtrace: `gadk-cloudtrace` (the Cloud Trace v1 read client) depends on exactly `gadk-model`
  (HTTP seam, `gcp-auth`) and `gadk-platform` (timestamp text); `gadk-console` (its trace reads)
  and `gadk-eval-monitor` (the Cloud Trace transcript source) depend on it.
- bigquery: `gadk-bigquery` (the BigQuery toolset) depends on exactly `gadk-agent`, `gadk-engine`,
  `gadk-model`, `gadk-platform` (timestamp text) and `gadk-session`; it may depend on
  `gadk-engine` (its tools are function tools),
  and the façade (feature `bigquery`, optional), `gadk-analytics` (its BigQuery client),
  `gadk-console` (its BigQuery trace source) and `gadk-memory-bigquery` (its client and
  identifier checks) depend on it.
- memory-bigquery: `gadk-memory-bigquery` (the BigQuery vector-search memory service) depends on
  exactly `gadk-memory`, `gadk-session`, `gadk-genai`, `gadk-bigquery` (its client and
  identifier checks), `gadk-model` (REST transport and `gcp-auth`, for `VertexEmbedder`) and
  `gadk-platform` (the user agent); only the façade depends on it, optionally (feature
  `memory-bigquery`).
- analytics: `gadk-analytics` (the typed queries over the agent-analytics table) depends on
  exactly `gadk-bigquery` (its client), `gadk-eval-monitor` (the price tables of its costs),
  `gadk-platform` (timestamp text) and, optionally (its `test-util` feature, for the fake HTTP
  client of `testutil`), `gadk-model`; it never depends on `gadk-engine` directly. Only
  `gadk-console` depends on it, normally and, with `test-util`, as a dev-dependency.
- console-client: `gadk-console-client` (the typed client of the console's JSON API) depends on
  exactly `gadk-platform` (timestamp text), and no crate depends on it normally; `gadk-console`
  may dev-depend on it (its client conformance tests).
- openapi: `gadk-openapi` (the OpenAPI toolset) depends on exactly `gadk-agent`, `gadk-auth` and
  `gadk-genai`; it is a gadk-auth dependent (its tools send requests through `gadk_auth::client`),
  and only the façade depends on it (feature `openapi`, optional).
- decide: `gadk-decide` (decisions, guardrails and the router) depends on exactly `gadk-genai`,
  `gadk-model`, `gadk-gemini` and `gadk-agent` (its guard callbacks and router agent); it may
  dev-depend on `gadk-engine` (its agent tests). The façade (feature `decide`) and `gadk-eval`
  (feature `decide`, its `DecideJudge`) depend on it optionally, and `gadk-eval-monitor` (the
  `--judge-backend decide` judge) depends on it.
"""
import pathlib, sys, tomllib

ALLOWED = {
    "gadk-genai": {"gadk-platform"},  # 6: Go durations (gadk_platform::go_parse_duration)
    "gadk-platform": set(),
    "gadk-model": {"gadk-genai", "gadk-platform"},  # gadk_platform::redact (rest::redact_error_body)
    "gadk-gemini": {"gadk-genai", "gadk-model", "gadk-platform"},
    "gadk-session": {"gadk-genai", "gadk-model", "gadk-platform"},
    "gadk-httprr": {"gadk-model"},
    "gadk-artifact": {"gadk-genai", "gadk-platform"},
    "gadk-memory": {"gadk-genai", "gadk-session"},
    "gadk-agent": {"gadk-genai", "gadk-platform", "gadk-model", "gadk-session", "gadk-artifact", "gadk-memory"},
    "gadk-engine": {"gadk-agent", "gadk-genai", "gadk-platform", "gadk-model", "gadk-session",
                    "gadk-artifact", "gadk-memory", "gadk-gemini", "gadk-httprr"},
    "gadk-tools": {"gadk-agent", "gadk-engine", "gadk-genai", "gadk-model", "gadk-platform",
                   "gadk-session", "gadk-memory", "gadk-artifact"},
    "gadk-auth": {"gadk-agent", "gadk-platform", "gadk-session"},
    "gadk-mcp": {"gadk-agent", "gadk-auth", "gadk-genai", "gadk-platform"},
    "gadk-anthropic": {"gadk-genai", "gadk-model", "gadk-platform"},
    "gadk-openai": {"gadk-genai", "gadk-model", "gadk-platform"},
    "gadk-session-database": {"gadk-session", "gadk-model", "gadk-platform"},
    "gadk-session-firestore": {"gadk-session", "gadk-firestore", "gadk-model", "gadk-platform"},
    "gadk-artifact-gcs": {"gadk-artifact", "gadk-genai", "gadk-model", "gadk-platform"},
    "gadk-vertexai": {"gadk-session", "gadk-memory", "gadk-genai", "gadk-model", "gadk-platform",
                      "gadk-tools", "gadk-agent", "gadk-artifact"},
    "gadk-server": {"gadk-agent", "gadk-engine", "gadk-session", "gadk-memory", "gadk-artifact",
                    "gadk-genai", "gadk-model", "gadk-platform"},
    "gadk-a2a": {"gadk-agent", "gadk-engine", "gadk-session", "gadk-genai", "gadk-model", "gadk-auth",
                 "gadk-platform", "gadk-server"},
    "gadk-launcher": {"gadk-agent", "gadk-engine", "gadk-session", "gadk-artifact", "gadk-memory",
                      "gadk-genai", "gadk-model", "gadk-platform", "gadk-server", "gadk-a2a",
                      "gadk-telemetry"},
    "gadk-agentregistry": {"gadk-agent", "gadk-auth", "gadk-platform", "gadk-a2a", "gadk-mcp"},
    "gadk-telemetry": {"gadk-engine", "gadk-model", "gadk-platform"},
    "gadk-cli": {"gadk-platform", "gadk-vertexai", "gadk-server", "gadk-model"},
    "gadk-goyaml": {"gadk-platform"},
    "gadk-configurable": {"gadk-agent", "gadk-engine", "gadk-genai", "gadk-model", "gadk-gemini",
                          "gadk-goyaml", "gadk-launcher", "gadk-mcp", "gadk-platform",
                          "gadk-session", "gadk-tools"},
    "gadk-agentanalytics": {"gadk-agent", "gadk-engine", "gadk-genai", "gadk-model", "gadk-platform",
                            "gadk-session"},
    "gadk-prompts": {"gadk-agent", "gadk-engine", "gadk-platform"},
    "gadk-firestore": {"gadk-model", "gadk-platform"},
    "gadk-prompts-firestore": {"gadk-prompts", "gadk-firestore", "gadk-model", "gadk-platform"},
    "gadk-prompts-cli": {"gadk-platform", "gadk-prompts", "gadk-prompts-firestore"},
    "gadk-cloudtrace": {"gadk-model", "gadk-platform"},
    "gadk-bigquery": {"gadk-agent", "gadk-engine", "gadk-model", "gadk-platform", "gadk-session"},
    "gadk-memory-bigquery": {"gadk-memory", "gadk-session", "gadk-genai", "gadk-bigquery",
                             "gadk-model", "gadk-platform"},
    "gadk-openapi": {"gadk-agent", "gadk-auth", "gadk-genai"},
    "gadk-analytics": {"gadk-bigquery", "gadk-eval-monitor", "gadk-model", "gadk-platform"},
    "gadk-console-client": {"gadk-platform"},
    "gadk-console": {"gadk-cloudtrace", "gadk-model", "gadk-prompts", "gadk-prompts-cli",
                     "gadk-eval", "gadk-eval-monitor", "gadk-bigquery", "gadk-analytics",
                     "gadk-platform"},
    "gadk-eval": {"gadk-agent", "gadk-decide", "gadk-engine", "gadk-genai", "gadk-model",
                  "gadk-platform", "gadk-prompts", "gadk-session"},
    "gadk-guard": {"gadk-eval", "gadk-model", "gadk-platform", "gadk-prompts"},
    "gadk-eval-monitor": {"gadk-agent", "gadk-cloudtrace", "gadk-decide", "gadk-engine",
                          "gadk-eval", "gadk-gemini", "gadk-guard", "gadk-model",
                          "gadk-platform", "gadk-prompts", "gadk-prompts-cli"},
    "gadk-decide": {"gadk-genai", "gadk-model", "gadk-gemini", "gadk-agent"},
    "gadk": {"gadk-genai", "gadk-platform", "gadk-model", "gadk-session", "gadk-gemini",
             "gadk-agent", "gadk-engine", "gadk-tools", "gadk-auth", "gadk-mcp", "gadk-artifact",
             "gadk-memory", "gadk-anthropic", "gadk-openai", "gadk-session-database",
             "gadk-session-firestore", "gadk-artifact-gcs", "gadk-vertexai", "gadk-server",
             "gadk-a2a", "gadk-launcher", "gadk-agentregistry", "gadk-telemetry",
             "gadk-agentanalytics", "gadk-prompts", "gadk-prompts-firestore", "gadk-eval",
             "gadk-bigquery", "gadk-openapi",
             "gadk-memory-bigquery", "gadk-decide", "gadk-guard", "gadk-configurable"},
}
# (crate, dependency) normal edges that must be `optional = true`.
OPTIONAL = {("gadk-engine", "gadk-gemini"), ("gadk-engine", "gadk-httprr"), ("gadk-a2a", "gadk-server"),
            ("gadk-launcher", "gadk-server"), ("gadk-launcher", "gadk-a2a"),
            ("gadk-agentregistry", "gadk-a2a"), ("gadk-agentregistry", "gadk-mcp"),
            ("gadk", "gadk-telemetry"), ("gadk", "gadk-agentanalytics"),
            ("gadk-prompts-cli", "gadk-prompts-firestore"), ("gadk", "gadk-prompts"),
            ("gadk", "gadk-prompts-firestore"), ("gadk", "gadk-eval"),
            ("gadk", "gadk-bigquery"), ("gadk-analytics", "gadk-model"),
            ("gadk", "gadk-openapi"), ("gadk", "gadk-session-firestore"),
            ("gadk", "gadk-memory-bigquery"), ("gadk", "gadk-decide"),
            ("gadk-eval", "gadk-decide"), ("gadk", "gadk-guard"),
            ("gadk", "gadk-configurable"), ("gadk-configurable", "gadk-launcher")}
FACADE = "gadk"  # no crate may dev-depend on the façade
ENGINE_DEPENDENTS = ("gadk", "gadk-tools", "gadk-server", "gadk-a2a", "gadk-launcher",
                     "gadk-agentregistry", "gadk-telemetry", "gadk-configurable",
                     "gadk-agentanalytics", "gadk-prompts", "gadk-eval", "gadk-bigquery",
                     "gadk-eval-monitor")  # the only crates that may depend on gadk-engine
ENGINE_DEV_DEPENDENTS = ("gadk-decide",)  # crates that may dev-depend (never depend) on gadk-engine
TOOLS_DEPENDENT = "gadk"  # the only crate that may depend on gadk-tools
OPENAI_DEPENDENT = "gadk"  # the only crate that may depend on gadk-openai (3b)
LICENSE_OVERRIDES = {
    "gadk-goyaml": "Apache-2.0 AND MIT",  # libyaml-derived files stay MIT
    "gadk-server": "Apache-2.0 AND BSD-3-Clause",  # authn/jwks.rs: google-api-go-client
    "gadk-agentanalytics": "Apache-2.0 AND BSD-3-Clause",  # vendored protobuf well-known types
}


def reaches(src, dst, seen=None):
    """True when `src` depends on `dst` through ALLOWED edges (transitively)."""
    seen = seen if seen is not None else set()
    for d in ALLOWED.get(src, ()):
        if d == dst:
            return True
        if d not in seen:
            seen.add(d)
            if reaches(d, dst, seen):
                return True
    return False


def check(repo):
    repo = pathlib.Path(repo)
    errs = []
    names = set()
    for manifest in sorted(repo.glob("crates/*/Cargo.toml")):
        rel = manifest.relative_to(repo)
        data = tomllib.loads(manifest.read_text())
        name = data["package"]["name"]
        names.add(name)
        for table in ("dependencies", "dev-dependencies", "build-dependencies"):
            for dep, spec in data.get(table, {}).items():
                if dep == name and isinstance(spec, dict) and spec.get("path") == ".":
                    continue  # self dev-dependency enabling test features
                if not (isinstance(spec, dict) and spec.get("workspace") is True and "version" not in spec):
                    errs.append(f"{rel}: [{table}] {dep} must be {{ workspace = true }}")
        for key in ("version", "edition", "rust-version", "license", "repository"):
            if key == "license" and name in LICENSE_OVERRIDES:
                if data["package"].get(key) != LICENSE_OVERRIDES[name]:
                    errs.append(f"{rel}: package.license must be {LICENSE_OVERRIDES[name]!r}")
                continue
            if data["package"].get(key) != {"workspace": True}:
                errs.append(f"{rel}: package.{key} must be inherited")
        if name not in ALLOWED:
            errs.append(f"{rel}: crate {name} is missing from the ALLOWED edge table")
            continue
        normal = data.get("dependencies", {})
        have = {d for d in normal if d.startswith("gadk")}
        for d in sorted(have - ALLOWED[name]):
            errs.append(f"{rel}: dependency edge {name} -> {d} is not allowed")
        for d in sorted(ALLOWED[name] - have):
            errs.append(f"{rel}: required dependency edge {name} -> {d} is missing")
        for crate, d in sorted(OPTIONAL):
            if crate == name and d in normal and not (isinstance(normal[d], dict) and normal[d].get("optional") is True):
                errs.append(f"{rel}: {name} -> {d} must be optional = true")
        for d in sorted(x for x in data.get("dev-dependencies", {}) if x.startswith("gadk")):
            if d == name:
                continue
            if d == "gadk-engine" and name not in ENGINE_DEPENDENTS + ENGINE_DEV_DEPENDENTS:
                errs.append(f"{rel}: only gadk, gadk-tools, gadk-server, gadk-a2a, gadk-launcher, gadk-agentregistry, gadk-telemetry, gadk-configurable, gadk-agentanalytics, gadk-prompts, gadk-eval, gadk-bigquery and gadk-eval-monitor may depend on gadk-engine (dev-dependency)")
            elif d == "gadk-tools" and name != TOOLS_DEPENDENT:
                errs.append(f"{rel}: only {TOOLS_DEPENDENT} may depend on gadk-tools (dev-dependency)")
            elif d == "gadk-openai" and name != OPENAI_DEPENDENT:
                errs.append(f"{rel}: only {OPENAI_DEPENDENT} may depend on gadk-openai (dev-dependency)")
            elif reaches(d, name) or d == FACADE:
                errs.append(f"{rel}: dev-dependency {name} -> {d} creates a cycle")
    for missing in sorted(set(ALLOWED) - names):
        errs.append(f"ALLOWED names crate {missing}, which is not a workspace member under crates/")
    return errs


def main():
    repo = pathlib.Path(__file__).resolve().parent.parent
    errs = check(repo)
    for e in errs:
        print(e, file=sys.stderr)
    return 1 if errs else 0


if __name__ == "__main__":
    sys.exit(main())
