# gadk-mcp

The tools of a Model Context Protocol (MCP) server as a gadk toolset, built on
[`rmcp`](https://crates.io/crates/rmcp) (re-exported as `gadk_mcp::rmcp`). `new` turns a
`Config` into an `McpToolset`: it lists the server's tools (`tools/list`, every page) and exposes
each one as an `McpTool` whose declaration carries the server's input and output schemas
unchanged. Running a tool calls `tools/call` and shapes the result the way ADK does
(`{"output": …}`, `Tool execution failed.` when the server reports `isError`, and
`format_mcp_content` for text, resources, images and audio).

Transports (`McpTransport`):

- `Endpoint(url)`: streamable HTTP with a default client;
- `StreamableHttp { url, client, headers }`: streamable HTTP with your `reqwest::Client` and
  extra headers;
- `Command(builder)`: a child process speaking MCP over stdio;
- `Custom(factory)`: any rmcp client transport through a `TransportFactory` (with
  `serve_client`).

The legacy SSE client transport is not supported. Most applications use this crate through the
`gadk` façade (`gadk::mcp`, feature `mcp`, on by default).

## Example

```rust
use std::sync::Arc;
use gadk_mcp::{Config, McpToolset, McpTransport};

// Inside an async fn returning Result.
let mut cfg = Config::new(McpTransport::Command(Arc::new(|| {
    let mut cmd = tokio::process::Command::new("npx");
    cmd.args(["-y", "@modelcontextprotocol/server-filesystem", "/tmp"]);
    cmd
})));
cfg.prefix = "fs".into(); // tools appear as fs_<name>
let toolset: Arc<McpToolset> = Arc::new(gadk_mcp::new(cfg)?);

// LlmAgentConfig { toolsets: vec![toolset.clone()], .. }
// … run the agent …
toolset.close().await?;
```

## Behaviour

- The session connects lazily on first use. An operation that fails because the connection was
  lost pings the session, reconnects once and retries.
- `Config::auth` (streamable HTTP only) applies a `gadk-auth` credential provider to every
  request. The toolset keeps one MCP session per distinct credential, closes sessions idle for
  10 minutes and keeps at most 64 open.
- `Config::prefix` exposes each tool as `<prefix>_<name>`, so two servers' same-named tools can
  serve one agent; the server is still called with its own name. `tool_filter` sees the server's
  names.
- `require_confirmation` / `require_confirmation_provider` gate calls behind a
  Human-in-the-Loop confirmation; `metadata_provider` supplies `_meta` for each call.
- Every HTTP request carries the ADK tracking headers (`user-agent`, `x-goog-api-client`).
- A server can repeat the credential it was sent. Results, errors and notifications have it replaced
  by `<redacted>`, also when it is encoded or cut. A credential shorter than 8 bytes is only found
  behind its scheme (`Bearer test`), so use longer ones.
  A static header counts as a credential only if its name says so (such as `x-api-key`) or its value
  is marked sensitive; for other secrets use `auth`.
- `to_mcp_tool` goes the other way: it turns a gadk tool into an MCP tool definition.
- Close a toolset with `McpToolset::close` when done; dropping it cancels its sessions without
  waiting.

## Per-user consent

With `auth` set to a provider that asks the end user for consent (such as
`gadk_auth::OAuth2UserProvider`), a user who has not granted access yet gets one tool instead of the
server's tools: `<prefix>_authorize` (`mcp_authorize` without a prefix). When the model calls it,
the user is asked through `adk_request_credential` (the launcher's console prints the consent URL),
and after the answer the tool returns `{"status": "authorized", …}`. If the listing still needs
consent after the user's answer, the authorize tool returns `{"status": "consent_failed", …}`
(`gadk_auth::consent::consent_failed_result`) instead of an error, so the model tells the user
rather than asking again. The server's tools are listed from the next step on. `tool_filter` does
not apply to the authorize tool.

A tool call whose credential needs consent again (for example a revoked refresh token) returns
`{"status": "authorization_required", "message": "Access to this server is needed again. Call
<authorize> to ask the user, then retry. If <authorize> is not available, tell the user the server
refused access and do not retry."}`, and the next step offers the authorize tool when its listing
needs consent too. Consent that surfaces only inside an HTTP request, rather than when the
credential is resolved before it, fails the call as an ordinary error.

Set `prefix` when an agent has more than one MCP toolset with `auth`, so their authorize tools
have different names. Without distinct prefixes, two such toolsets that both need consent fail
the step with `duplicate tool "mcp_authorize" from tool set … and tool set …; give each MCP
toolset with auth a distinct prefix`. See the `oauth_bigquery_mcp` example in the `gadk` crate.

## Features

- `testutil`: in-process MCP test servers (`gadk_mcp::testutil`) and the
  `gadk-mcp-stdio-test-server` binary.
