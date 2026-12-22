# gadk-openapi

An OpenAPI toolset for [gadk](../../README.md) agents. It turns an OpenAPI 3.0 or 3.1 document
(JSON or YAML) into tools, one per operation, so an agent can call any REST API that has a spec.

## Quick start

```rust,ignore
use std::sync::Arc;
use gadk::openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset};

// From a string (`text.parse()`), a file (`OpenApiSpec::from_file`), a URL, Google API Hub
// (`fetch_api_hub`) or Google Application Integration (`fetch_integration`):
let spec = OpenApiSpec::fetch("https://petstore3.swagger.io/api/v3/openapi.json").await?;
let petstore = Arc::new(OpenApiToolset::new(
    &spec,
    OpenApiConfig::new()
        .prefix("petstore")
        .auth(gadk::auth::static_token(std::env::var("PETSTORE_TOKEN")?)),
)?);
for skipped in petstore.skipped_operations() {
    eprintln!("skipped {} {}: {}", skipped.method, skipped.path, skipped.reason);
}
// LlmAgentConfig { toolsets: vec![petstore], .. }
```

Enable it in the `gadk` crate with the `openapi` feature (`gadk::openapi`), or depend on
`gadk-openapi` directly. See `crates/gadk/examples/openapi_agent.rs` for a full agent over an
embedded Open-Meteo forecast spec on `gemini-3.8-flash` (Vertex AI, location `us`).

## Tools

- **Name:** the snake_case of `operationId` (`listPets` → `list_pets`, `getHTTPResponse` →
  `get_http_response`, `2fa` → `op_2fa`). Without an `operationId` the name comes from the
  method and path (`GET /pets/{petId}` → `get_pets_pet_id`). Names are cut to 64 bytes; two
  operations with the same name fail `OpenApiToolset::new` with `Error::DuplicateName`.
- **Description:** `summary` and `description` separated by a blank line, or whichever exists,
  or `<METHOD> <path>`; at most 1,024 characters.
- **Arguments:** one property per path, query and header parameter (named after the parameter,
  with characters outside `[A-Za-z0-9_]` turned into `_`), plus `body` for an
  `application/json` (or `application/<x>+json`) request body. When two parameters map to the
  same property, or one maps to `body`, each gets a `_<in>` suffix (`id_path`, `id_query`).
  Two properties that still clash after the suffix fail `OpenApiToolset::new` with
  `Error::DuplicateName` (named `<tool>.<property>`).
- **Schemas:** local `$ref`s (`#/components/…`) are expanded inline. A `$ref` that repeats
  on its own path (recursion), is more than 8 levels deep, or comes after a schema has grown
  past 10,000 nodes becomes `{}`, so large and recursive specs still load. `nullable`,
  `discriminator`, `xml`, `example` and `externalDocs` are removed, and in a 3.0 document
  `nullable: true` becomes `type: [T, "null"]`.
- **Skipped operations:** an operation with a cookie parameter, one with a parameter whose `in`
  is unknown (reason `parameter <name> has unsupported location "<in>"`), one whose request
  body has no JSON content type, and every operation of a path item that is itself a `$ref`.
  They are listed by `OpenApiToolset::skipped_operations()`.

## Configuration

| `OpenApiConfig` method | Default | Effect |
|---|---|---|
| `base_url(url)` | `servers[0].url` | Base of every request URL. Server variables take their defaults; a relative server URL is resolved against the URL a fetched spec came from. The base must be absolute and have no query or fragment, else `new` fails with `Error::NoBaseUrl`. |
| `auth(provider)` | none | Sends every request through `gadk_auth::client` with this credential provider. |
| `query_api_key(name, value)` | none | Appends `name=value` to every query string. |
| `prefix(prefix)` | `""` | Exposes each tool as `<prefix>_<name>` (at most 64 bytes, else `Error::NameTooLong`). |
| `tool_filter(predicate)` | all tools | Keeps the tools the predicate accepts; it sees the unprefixed names. |
| `require_confirmation(mode)` | `Mutating` | `Mutating`, `Always` or `Never`. |
| `confirmation_provider(provider)` | none | Decides per call, overriding the mode; called with the exposed name and the args. |
| `header(name, value)` | none | Adds a header to every request. |
| `timeout(duration)` | 30 s | Limit on one whole call, body read included. |
| `max_response_bytes(n)` | 262,144 | Longer bodies are cut. |

A large spec makes many declarations. Keep only the operations the agent needs with an
allow-list:

```rust,ignore
use gadk::agent::toolset::allowed_tools_predicate;

let config = OpenApiConfig::new()
    .tool_filter(allowed_tools_predicate(&["find_pets_by_status", "get_pet_by_id"]));
```

## Auth

- `auth(provider)` takes any `gadk_auth` credential provider: `static_token` (a bearer token),
  `api_key(name, value)` (a header), `token_source`, `adc` or `service_account`. A request
  rejected with 401 or 403 is retried once with a refreshed credential only when the provider
  is a refreshing provider, such as `gadk_auth::gcp::new_provider` (feature `gcp`) or your own
  `RefreshingProvider`. None of the five providers above retries; `adc` and `service_account`
  renew their tokens before they expire.
- `query_api_key(name, value)` puts an API key in the query string, for APIs that want it there.
- Both may be set. With neither, requests carry no credential.
- A server can repeat the credential it was sent. Results and errors have it replaced by
  `<redacted>`, also when it is encoded or cut. A credential shorter than 8 bytes is only found
  behind its scheme (`Bearer test`), so use longer ones.
  A configured static header counts as a credential only if its name says so (such as `x-api-key`);
  for other secrets use `auth`.

Credentials are not chosen from the document's `securitySchemes` (or a Discovery document's
`auth`): the toolset uses the provider you set.

## Per-user OAuth consent

With a per-user provider such as `gadk_auth::OAuth2UserProvider`, a tool asks the end user for
consent the first time it needs their token:

```rust,ignore
let calendar = Arc::new(OpenApiToolset::new(
    &OpenApiSpec::fetch_discovery("calendar", "v3").await?,
    OpenApiConfig::new()
        .auth(calendar_user) // an Arc<OAuth2UserProvider>
        .tool_filter(allowed_tools_predicate(&["events_list"])),
)?);
```

- The first call returns `{"status": "pending", "message": "waiting for the user to grant
  access"}` (no URL) and asks the client, through `adk_request_credential`, to show the
  consent URL.
- When the user answers, the engine runs the call again: the tool completes the consent and
  repeats the request once, inside its timeout. Later calls use the stored token.
- A second consent error after that repeat returns `{"status": "consent_failed", "message":
  "Access was granted but the server still refused it; tell the user instead of asking
  again."}` (`gadk_auth::consent::consent_failed_result`), so the model tells the user instead
  of asking again. A failed consent, or any other error after the repeat, is a tool error.

See `crates/gadk/examples/oauth_calendar.rs` for a console agent over Google Calendar, and the
gadk-auth README for the provider.

## Google APIs (Discovery)

Google APIs publish Discovery documents instead of OpenAPI. `OpenApiSpec` converts them:

```rust,ignore
use gadk::agent::toolset::allowed_tools_predicate;

let spec = OpenApiSpec::fetch_discovery("bigquery", "v2").await?;
let bigquery = Arc::new(OpenApiToolset::new(
    &spec,
    OpenApiConfig::new()
        .prefix("bigquery")
        .auth(gadk::auth::adc(&["https://www.googleapis.com/auth/cloud-platform"]))
        .tool_filter(allowed_tools_predicate(&["datasets_list", "tables_list"])),
)?);
```

- **Loading:**
  - `fetch_discovery(api, version)` reads
    `https://www.googleapis.com/discovery/v1/apis/{api}/{version}/rest`;
  - `fetch_discovery_url(url)` reads any Discovery URL;
  - `from_discovery(text)` converts a document you already have.

  Downloads have the same 30 s and 10 MiB limits as `fetch`.
- **Names:** a method's `id` without the API name (`bigquery.datasets.list` →
  `datasets_list`). Methods are taken in key order, top-level methods first.
- **Paths:** a `{+name}` path (one whose value contains slashes) is replaced by the method's
  `flatPath`. Each segment is its own string argument, so BigQuery's `projectId` becomes
  `projectsId` and Resource Manager's `projects.get` takes `projectsId` instead of
  `name = "projects/…"`.
- **Parameters:** method parameters keep their names; `repeated` ones are arrays. A
  parameter's `pattern`, `minimum` and `maximum` are dropped, and its `default` is converted
  to the parameter's type; a `default` that does not convert is dropped. The API-wide
  parameters (`alt`, `fields`, `key`, `prettyPrint`, `quotaUser`, …) are left out.
- **Schemas:** `schemas` become `components.schemas`. `any` is an unconstrained schema. A
  schema's `default` is converted to the schema's type and its `minimum` and `maximum` to
  numbers (Discovery writes them as strings); a value that does not convert is dropped.
- **Media:** media upload and download methods are plain JSON calls.
- **Skips:** a method with no `httpMethod` (listed with method `*`), a method whose
  `httpMethod` is not one of GET, PUT, POST, DELETE, PATCH, HEAD and OPTIONS, a `{+name}`
  method without a `flatPath`, or a second method on the same path and HTTP method, is
  listed by `OpenApiSpec::conversion_skipped()` and, after the
  toolset's own skips, by `OpenApiToolset::skipped_operations()`.

Large APIs make many tools, so keep only the ones the agent needs with `tool_filter`.

## Google API Hub and Application Integration

Two more loaders fetch a spec from Google Cloud with your credentials:

```rust,ignore
use gadk::auth::adc;
use gadk::openapi::{OpenApiConfig, OpenApiSpec, OpenApiToolset, RequireConfirmation};

// An API registered in API Hub: an API, a version or a spec.
let spec = OpenApiSpec::fetch_api_hub(
    "projects/my-project/locations/us-central1/apis/petstore",
    adc(&[]),
)
.await?;
// petstore_auth: the API's own credentials (for example gadk::auth::static_token(…)).
let petstore = Arc::new(OpenApiToolset::new(&spec, OpenApiConfig::new().auth(petstore_auth))?);

// The API triggers of an Application Integration integration.
let spec = OpenApiSpec::fetch_integration(
    "my-project",
    "us-central1",
    "order-lookup",
    &["api_trigger/order-lookup_API_1"],
    adc(&[]),
)
.await?;
let orders = Arc::new(OpenApiToolset::new(
    &spec,
    OpenApiConfig::new()
        .auth(adc(&[]))
        .require_confirmation(RequireConfirmation::Never),
)?);
```

- **API Hub names:** `projects/{p}/locations/{l}/apis/{a}`, optionally followed by
  `/versions/{v}` and then `/specs/{s}`. An API uses the first version the service lists,
  and a version its first spec. The spec's contents are read as JSON or YAML, like
  `text.parse()`.
- **Integration specs:** `fetch_integration` calls
  `https://{location}-integrations.googleapis.com/v1/projects/{p}/locations/{l}:generateOpenApiSpec`
  for the given triggers, with the header `x-goog-user-project: {project}`. Each trigger is
  one POST tool on the integration's execute endpoint. POST tools need confirmation unless
  the toolset sets `require_confirmation(RequireConfirmation::Never)`. If the generated spec's
  server URL is relative or wrong, set `OpenApiConfig::base_url`.
- **Two sets of credentials:** the credentials passed to the loader only fetch the spec. The
  tools use `OpenApiConfig::auth`: the API's own auth for an API Hub spec, and Google
  credentials (`adc(&[])`, the cloud-platform scope) for an integration.
- **IAM:**
  - `roles/apihub.viewer` to read from API Hub;
  - `roles/integrations.integrationViewer` (or any role with
    `integrations.apiTriggers.generateOpenApiSpec`) to generate an integration's spec;
  - `roles/integrations.integrationInvoker` to call it.
- **Other endpoints:** `fetch_api_hub_at(endpoint, …)` and `fetch_integration_at(endpoint, …)`
  take the service base URL, for a private endpoint or a test server.
- **Inputs:** `project` and `integration` must be non-empty without `/`, and `location` may
  only use ASCII `a-z`, `0-9` and `-`, since it becomes part of the default host name.
  Invalid inputs send nothing.
- **Errors:** a bad name or input, a missing version, spec or contents, and every HTTP failure
  are `Error::Fetch`. The message ends with up to 512 bytes of Google's error body. The
  Google loaders do not follow redirects, so they never send your credentials to another
  host; a 3xx reply is an `Error::Fetch` like any other non-2xx status. Contents or spec text
  that does not parse is `Error::Parse`, and an unsupported version is
  `Error::UnsupportedVersion`.

## Results

A call returns, for any HTTP status:

```json
{"status": 404, "body": {"error": "no such pet"}}
```

`body` is the parsed JSON when the response `Content-Type` is JSON and the bytes parse, else the
text (lossy UTF-8); an empty body is `null`. A body over `max_response_bytes` is cut, returned as
text, and the result gains `"truncated": true`. Redirects are not followed: a 3xx comes back as a
normal result.

A missing required argument, a non-object `args`, an object or array for a path or header
value, an object or a nested array for a query value (an array of scalars repeats the key), an
empty path value, or a path value that makes a `.` or `..` segment (alone or together with the
segment's other text, as `{x}{y}` with `.` and `.`) is `ToolError::InvalidArgument`, and no
request is sent. A transport failure is `ToolError::Execution` holding `Error::Timeout`,
`Error::Cancelled` (the invocation was cancelled) or `Error::Request` (connection, DNS, the
credential provider, or the body read).

## Confirmation

By default (`RequireConfirmation::Mutating`) calls of `post`, `put`, `patch` and `delete`
operations need the user's confirmation. Such a call requests confirmation and returns
`ToolError::ConfirmationRequired` without sending anything; once the user confirms, the call is
sent, and a rejected call returns `ToolError::ConfirmationRejected`. `Always` confirms every call
and `Never` none; a `confirmation_provider` overrides the mode per call.

## Limits

Not supported: Swagger 2.0, remote `$ref`s, cookie parameters, form and multipart bodies,
choosing credentials from `securitySchemes`, response schemas in the declaration, and streaming
responses. Fetched documents are limited to 10 MiB and 30 s.

## Integration Connectors

`ConnectorToolset` turns a Google Integration Connectors connection's entity operations and
actions into tools. Every call goes through the project's `ExecuteConnection` Application
Integration integration, the same way Python ADK's `ApplicationIntegrationToolset` does.

```rust
use gadk_openapi::{ConnectorConfig, ConnectorToolset, OpenApiConfig};

let toolset = ConnectorToolset::fetch(
    ConnectorConfig::new("my-project", "us-central1", "jira-conn")
        .entity_operations("Issues", &[])           // every operation Issues supports
        .entity_operations("Projects", &["LIST", "GET"])
        .actions(&["ExecuteCustomQuery"])
        .tool_instructions("Only touch project ABC."),
    OpenApiConfig::new().prefix("jira"),             // jira_list_issues, …
)
.await?;
```

- **Setup:**
  - Create the connection in Integration Connectors.
  - Provision the `ExecuteConnection` integration in the same project and region. The
    Application Integration console offers it when you first set up a connector task; a
    different integration name goes in `ConnectorConfig::integration`.
  - The credentials (Application Default Credentials by default, or
    `ConnectorConfig::credentials`) need `roles/connectors.viewer` to read the schemas and
    `roles/integrations.integrationInvoker` to run the calls.
- **Setup notes:**
  - A connection created through the Connectors REST API without authentication still needs
    `"authConfig": {"authType": "AUTH_TYPE_UNSPECIFIED"}`. Without it the connection goes to
    state `ERROR` with "Unable to create a connector instance."; the cause ("No Auth type
    configured") shows only in the connection's Cloud Logging logs, turned on with
    `logConfig.enabled`.
  - For the BigQuery connector, the connection's service account needs
    `roles/bigquery.jobUser` and `roles/bigquery.readSessionUser` on the project, and
    `roles/bigquery.dataViewer` on the dataset (plus `roles/bigquery.dataEditor` for create,
    update and delete). List calls use the BigQuery Storage Read API; without
    `readSessionUser` they fail with "does not have 'bigquery.readsessions.create' permission".
  - An entity only offers the operations its schema lists; a BigQuery table without a primary
    key, for example, has no GET. Asking for an unsupported operation in `entity_operations`
    fails with an error naming the supported ones.
- **Tools:**
  - Each entity gets `list_{entity}`, `get_{entity}`, `create_{entity}`, `update_{entity}` and
    `delete_{entity}`, as the entity supports them. The names are in snake_case.
  - Each action becomes a tool named after its display name.
  - `ExecuteCustomQuery` becomes a query tool taking `query`, `pageSize` and `timeout`.
  - The connection, service, host, operation and entity or action are filled in by the tool; the
    model never sets them.
- **Building:** `fetch` reads each schema through a long-running operation, polled every second
  for up to five minutes (`poll_interval`, `poll_timeout`). A cold connection can take a while.
- **Confirmation:** list and get run straight away. Create, update, delete, actions and the query
  tool need confirmation unless `OpenApiConfig::require_confirmation` says otherwise.
- **Results:**
  - A call returns `{"result": <connectorOutputPayload>}`, plus `"nextPageToken"` when there are
    more records.
  - An error status comes back as `{"status", "error"}`. A 404 adds a `"hint"` that the
    integration may not be provisioned.
- **Not used:** `OpenApiConfig::base_url`, `auth` and `query_api_key` are not used and are
  rejected.
- **Not supported:** per-user end-user auth for the connection.

## License

Apache-2.0.
