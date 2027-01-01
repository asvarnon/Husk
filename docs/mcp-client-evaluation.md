# Streamable HTTP MCP client evaluation

This note evaluates whether Husk should add a thin Streamable HTTP MCP client beside the existing HTTP manifest executor. The question comes from issue #50 and from services such as `homelab-mcp`, which expose tools over MCP rather than a fixed REST contract.

Husk v0.8 already loads integrations from TOML or JSON manifests. Each operation is an HTTP method, path, allowlisted response, and one of `read`, `auto_write`, or `confirm_write`. Dispatch, timeouts, body caps, Confirm, and `/integrations` inspection all go through that path. A new adapter would have to preserve those guarantees.

## Discovery

MCP Streamable HTTP discovery is not a static file. A client must:

1. POST `initialize` and accept either `application/json` or `text/event-stream`.
2. Send `notifications/initialized`.
3. Page through `tools/list` until `nextCursor` is empty.
4. Keep any `Mcp-Session-Id` on later requests, and start a new session after HTTP 404.
5. Optionally hold a GET SSE stream for server notifications such as `notifications/tools/list_changed`.

That is a session protocol, not a request/response REST call. Manifests discover tools at process start from files Husk already validated. MCP discovery would run at startup or on first use, then have to freeze a tool list the model can see. If the server later adds a tool, Husk would either ignore it until restart or advertise an unreviewed operation.

`homelab-mcp` in this evaluation exposes a small read surface (`scan_nodes`, `scan_cluster`, `get_dhcp_leases`). Those operations can be wrapped as HTTP manifests if the same process also offers REST, or as a future adapter. Discovery alone does not justify a second runtime.

## Mapping MCP tools to Husk access tiers

MCP `tools/list` returns a name, description, and JSON Schema. Optional `annotations` (`readOnlyHint`, `destructiveHint`, `idempotentHint`) are advisory. The spec says clients must treat annotations as untrusted unless they come from a trusted server.

Husk cannot map that output onto access tiers automatically:

- A missing annotation is not a read. Fail-closed policy would have to treat every discovered tool as `confirm_write`.
- `readOnlyHint: true` is a hint, not a permission. A compromised or buggy server could mark a write as read-only.
- Confirm previews need bound argument names. MCP schemas can be nested objects, arrays, or `anyOf`, which Husk manifests currently reject in favor of flat string, integer, and boolean params.
- Hidden sources (`invoker`, `guild`, `config`) have no MCP equivalent. The model would see every argument unless Husk added a second allowlist.

A safe mapping would still need a Husk-side policy file: which MCP tools are enabled, which tier each one uses, which arguments the model may set, and which response fields are projected. That policy file is a manifest by another name. Without it, MCP discovery would bypass the v0.8 fail-closed rules.

## Timeouts

Husk integration calls already use a per-tool timeout (default 10s, max 30s), the remaining LLM round budget, a streaming body cap, and in-turn fast failure after a timeout or connect error.

Streamable HTTP complicates that budget:

- One `tools/call` may return JSON immediately or open an SSE stream that stays open until the JSON-RPC result arrives.
- The server may send unrelated notifications on the same stream.
- Session setup (`initialize` + `tools/list`) is extra round trips before the first useful call.
- A hung SSE stream can outlive the HTTP headers. The client must cap both idle time and total time, and must not treat a disconnect as success.

Those controls are implementable, but they are a second timeout stack. The current executor already covers REST integrations, including the game-server bridge and Raid-Helper.

## Maintenance cost

A thin client would still own:

- Protocol version negotiation and the older HTTP+SSE fallback.
- JSON-RPC ids, errors, and `isError` tool results.
- Session lifetime, 404 recovery, and optional DELETE on shutdown.
- SSE parsing, including batched JSON-RPC messages.
- Schema translation into the tool definitions Husk already builds from manifests.
- Auth header handling, secret storage, and the same HTTPS / redirect rules as `executor.rs`.
- Tests for initialize, pagination, SSE vs JSON, session expiry, and Confirm mapping.

MCP is still moving. Streamable HTTP replaced HTTP+SSE in 2025-03-26, and servers in the wild still differ on sessions, SSE, and auth. Each change would land in Husk even when no guild uses MCP.

The manifest path already lets an operator add a service without a rebuild (`HUSK_MANIFESTS_DIR`). For `homelab-mcp`-style tools, a small HTTP sidecar or a REST facade keeps one dispatch path, one Confirm path, and one inspection path.

## Recommendation

**Do not add a Streamable HTTP MCP client in v0.8.** The acceptance criteria for Raid-Helper and the game-server bridge are met by HTTP manifests. An MCP adapter is not required for those flows.

Revisit an adapter only when all of the following are true:

1. A target service is MCP-only and cannot reasonably expose the same operations as HTTP JSON.
2. Husk has a reviewed policy file that assigns each imported tool an access tier, argument allowlist, and response projection. Discovery must not grant `read` or `auto_write` from MCP annotations alone.
3. Session, SSE, and timeout handling can reuse the existing executor caps and secret-safe errors.
4. The maintenance cost is justified by more than one production integration.

Until then, keep HTTP manifests as the only outbound integration path. Operators who run `homelab-mcp` can put a narrow HTTP facade in front of the tools they want Husk to call, then load that facade through a manifest.
