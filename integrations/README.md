# Connecting MemoryPilot to a product

These notes are about the server crate (`crates/memorypilot-server`), which is in progress and is not part of the released binaries. The desktop MemoryPilot (one binary, one SQLite file) is described in the main README.

## Isolation rule

One product or one customer is one empty tenant, or its own instance (the Docker image on its side, with its own Postgres database). Never a personal desktop database, and never two customers in the same tenant: no data passes from one customer to another. Only credentials are encrypted per tenant; a customer who does not want the host to be able to read its memories hosts the image itself.

## claude.ai and ChatGPT (server)

1. Deploy `memorypilot-server` with `MEMORYPILOT_PUBLIC_URL=https://…` and `MEMORYPILOT_ALLOWED_ORIGINS=https://claude.ai,https://chatgpt.com`.
2. Create a tenant, a space, and a key with `read,write,subjects`.
3. In Claude or ChatGPT: a custom MCP connector, URL `https://…/mcp`.
4. The client discovers OAuth (`/.well-known/oauth-authorization-server`), registers, and opens `/oauth/authorize`.
5. Paste the key. Optional: an end-user id. Each person gets their own `mpt_` token.

## A mobile app

The app speaks HTTP like the SDKs. In Dart:

```dart
final client = MemoryPilot(baseUrl: 'https://…', apiKey: key).forSubject(userId);
await client.addMemory({'content': note});
```

From an iOS Shortcut: `POST https://…/v1/memories` with `Authorization: Bearer` and `X-MemoryPilot-Subject`.

## The desktop MemoryPilot

The desktop binary, with its SQLite file, is the memory of an agent in an editor. It is connected to no product and never talks to a server. A desktop MCP client that wants the same memory adds:

```json
{ "mcpServers": { "memorypilot": { "command": "MemoryPilot" } } }
```

## A web product (TypeScript SDK)

```ts
import { MemoryPilot } from "./sdks/typescript/src/index.js";

// One tenant (and API key) per customer of the product; end users inside it.
const memory = new MemoryPilot({
  baseUrl: process.env.MEMORYPILOT_URL!,
  apiKey: customerApiKey,
}).forSubject(userId);

await memory.addMemory({
  content: `${userId} publishes in ${locale}`,
  project: "monapp",
});
```

Two sites of two different customers never share a tenant: `forSubject` separates the users of one customer, not companies.

## A Flutter app (Dart SDK)

A path dependency on the SDK of this repository:

```yaml
memorypilot:
  path: sdks/dart
```

Then `MemoryPilot(baseUrl: …, apiKey: …).forSubject(userId)`.
