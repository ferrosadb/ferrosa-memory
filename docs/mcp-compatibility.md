# MCP compatibility

Ferrosa Memory supports MCP clients of the older revisions and, over HTTP, the main parts of the revision `2026-07-28`. This table says which parts.

| Surface | Status | Evidence and limits |
|---|---|---|
| Older revisions over stdio | Supported | `initialize`, `notifications/initialized`, tools, and current client workflows remain unchanged. |
| Older revisions over HTTP | Supported | Requests without the new headers are handled as before. Tests cover the clients in use, such as Claude Code. |
| `2026-07-28` over HTTP | Supported | Stateless `POST /mcp`, `server/discover`, per-request version/capability metadata, mirrored headers, modern result envelopes, and cache metadata are tested. |
| Tools | Supported | Deterministic `tools/list`, `tools/call`, input schemas, and a conservative structured-output envelope. There is no output schema for each tool yet. |
| Prompts | Supported subset | Static `forget`, `resume`, `recall`, and `remind` workflows through `prompts/list` and `prompts/get`. |
| Resources | Supported subset | Session task resources and workspace-wide active-task resources through `resources/list` and `resources/read`. |
| Subscriptions | Supported subset | `subscriptions/listen` streams updates for the task resources above. Other resource and catalog notifications are not advertised. |
| Progress and cancellation | Test fixture only | An opt-in, authenticated fixture validates request-scoped SSE progress and cancellation behavior. It is absent from production builds. |
| Authentication | HTTP Basic only | Each user belongs to a tenant. OAuth is not implemented. HTTPS is required on every address but the local one. |
| MCP Tasks extension | Not implemented | Ferrosa Memory session tasks are a product workflow, not the `io.modelcontextprotocol/tasks` extension. |
| MCP Apps | Not implemented | The visualizer is not advertised as an MCP App. |
| `2026-07-28` over stdio | Not implemented | Over stdio, use an older revision. |
| Official conformance tests | Not run | The tests of this repository cover the parts above. |

## Ask the server

`server/discover` returns what a running server supports. [MCP revision 2026-07-28](mcp-2026-07-28.md) shows the request. Do not assume from the protocol version alone that a server has every part of the revision.
