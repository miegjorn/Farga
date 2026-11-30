# Farga — Fractal Project Context Substrate

**Farga** (Occitan: *forge*) is the fractal project context substrate and collective-memory layer of the Occitan stack. Projects have nested components as first-class peers, each with their own context-map, agent, and lifecycle.

**Fondament defines the shape of context. Farga holds the content.**

Farga is simultaneously a git repository and a running service. The `docs/` file tree holds human-readable foundation documents (org, initiatives, projects). A SQLite graph database holds everything the system produces dynamically — artifacts, signals, decisions, patterns. Farga's own optimizer agent proposes improvements as pull requests against itself.

---

## Table of Contents

1. [Architecture Overview](#architecture-overview)
2. [Core Concepts](#core-concepts)
3. [Crate Structure](#crate-structure)
4. [farga-core](#farga-core)
5. [farga-server](#farga-server)
6. [REST API](#rest-api)
7. [MCP Server](#mcp-server)
8. [Database Schema](#database-schema)
9. [Optimizer Agent](#optimizer-agent)
10. [farga-cli](#farga-cli)
11. [Configuration](#configuration)
12. [Docs File Tree](#docs-file-tree)
13. [Consumers: Charradissa and Amassada](#consumers-charradissa-and-amassada)
14. [Testing](#testing)
15. [Dependencies](#dependencies)

---

## Architecture Overview

```
┌─────────────────────────────────────────────────────────────┐
│                        Occitan Stack                         │
│                                                             │
│   Charradissa (signals)        Amassada (artifacts)         │
│         │                            │                      │
│         └──────────────┬─────────────┘                      │
│                        │                                    │
│               farga-server (:7500)                          │
│               ┌─────────────────┐                           │
│               │  Axum HTTP API  │                           │
│               │  SQLite graph   │                           │
│               │  docs/ reader   │                           │
│               │  optimizer      │                           │
│               └────────┬────────┘                           │
│                        │                                    │
│              farga-core (library)                           │
│         FargaReader / FargaWriter traits                    │
│                                                             │
│   farga-cli ──── queries farga-server via HTTP              │
└─────────────────────────────────────────────────────────────┘
```

Farga uses two storage layers:

| Layer | Format | Contents | Git-friendly |
|---|---|---|---|
| Foundation | Markdown file tree (`docs/`) | org, initiative, project documents | Yes — fully |
| Dynamic | SQLite (`farga.db`) | nodes, edges, signals, artifacts | Yes — schema only |

`farga.db` is gitignored and regenerated from incoming writes. Schema migrations in `migrations/` are committed and reviewed as PRs. The optimizer agent's proposed changes to `docs/` and `migrations/` are also opened as PRs.

---

## Core Concepts

### Fractal Hierarchy

Farga organises context in four layers, each nestable:

| Layer | File path | NodeKind |
|---|---|---|
| Org | `docs/org.md` | `OrgLayer` |
| Initiative | `docs/initiatives/<id>.md` | `InitiativeLayer` |
| Project | `docs/projects/<id>/project.md` | `ProjectLayer` |
| Component | `docs/projects/<id>/<path>/component.md` | `ComponentLayer` |

Components are fractal — a project can contain arbitrary-depth sub-components, each a first-class peer with its own context-map, agent registration, and lifecycle.

### Context Maps

A context map is the assembled set of nodes contributed to an address. At dispatch time the server performs a graph traversal:

```
resolve(address):
  find all nodes WHERE address matches AND stale = FALSE
  follow contributes_to edges, ordered by weight DESC
  → assembled context chunks in priority order
```

The file tree (org/initiative/project foundation) is mirrored as graph nodes on startup and on hot-reload. Traversal unifies both storage layers into a single resolved context document.

### Signals

A `Signal` is a lightweight observation written by `ConciergeAgent` during room archival sweeps. Signals carry a `project`, `content`, and `source` (`"concierge"`, `"session"`, or `"manual"`). They are stored as `Signal` nodes in the SQLite graph and surfaced to the optimizer's convergence sweep.

### Artifacts

An `Artifact` is a structured output from an Amassada session — an ADR, implementation-notes document, test plan, or similar. Artifacts carry a `project`, `title`, `content`, `session_id`, and `kind` string. They are stored as `Artifact` nodes and participate in graph traversal.

### Proposals (FondamentProposals)

A `FondamentProposal` is a candidate for promotion to a Fondament primitive, identified by the optimizer agent during a scheduled sweep. Proposals are materialised as `FondamentProposal` nodes connected via `promotes_to` edges to the target Fondament primitive path, and opened as pull requests.

### Node and Edge Kinds

**Node kinds:**

| Kind | Source | Description |
|---|---|---|
| `OrgLayer` | file tree | Org culture and standing rules (mirrors `docs/org.md`) |
| `InitiativeLayer` | file tree | Strategic goal (mirrors `docs/initiatives/<id>.md`) |
| `ProjectLayer` | file tree | Project foundation (mirrors `docs/projects/<id>/project.md`) |
| `ComponentLayer` | file tree / sessions | Fractal component within a project, unlimited depth |
| `Artifact` | Amassada sessions | Session output (ADR, implementation notes, test plans…) |
| `Signal` | ConciergeAgent | Observation from room archival sweep |
| `Decision` | Sessions | Human-approved decision |
| `Pattern` | Optimizer agent | Cross-project pattern identified by sweep |
| `FondamentProposal` | Optimizer agent | Candidate for promotion to a Fondament primitive |
| `AuditEntry` | Gardian | Credential audit entry (long-term retention) |
| `GovernanceContribution` | Sessions / agents | Cross-project pattern submitted for governance assessment; carries narrative, lessons, reversibility, and impact scope |
| `KV` | KV API | Mutable, TTL-aware key/value entry for inter-instance coordination (see [KV store endpoints](#kv-store-endpoints)) |

**Edge kinds:**

| Kind | Meaning |
|---|---|
| `contributes_to` | This node feeds the assembled context for an address |
| `is_part_of` | Fractal nesting: component → project, project → initiative |
| `supersedes` | This node replaces an older one (older marked `stale = TRUE`) |
| `conflicts_with` | Optimizer-detected conflict, surfaced to a human |
| `derived_from` | This node was produced by combining other nodes |
| `referenced_by` | Cited in another node's content |
| `promotes_to` | FondamentProposal → target Fondament primitive path |

---

## Crate Structure

```
farga/
├── Cargo.toml                  # workspace root
├── farga-core/                 # traits, graph model, HTTP client — consumed as library
│   └── src/
│       ├── lib.rs
│       ├── error.rs            # FargaError, Result alias
│       ├── types.rs            # Node, Edge, Signal, Artifact, NodeKind, EdgeKind
│       ├── reader.rs           # FargaReader trait + HttpFargaReader
│       └── writer.rs           # FargaWriter trait + HttpFargaWriter
├── farga-server/               # HTTP service, SQLite graph, optimizer stub
│   └── src/
│       ├── main.rs             # startup, env config, axum serve
│       ├── lib.rs              # module declarations
│       ├── state.rs            # AppState (SqlitePool + DocsTree)
│       ├── db.rs               # insert_node, get_node, mark_stale, insert_edge, get_subgraph
│       ├── docs.rs             # DocsTree file tree reader
│       ├── librarian.rs        # background task: AI-assisted governance assessment (polls every 60s)
│       ├── optimizer.rs        # optimizer agent stubs (v0.2.0)
│       └── routes/
│           ├── mod.rs          # axum Router wiring
│           ├── audit.rs        # POST/GET /audit
│           ├── context.rs      # GET /context/…
│           ├── signals.rs      # POST/GET /signals
│           ├── artifacts.rs    # POST/GET /artifacts
│           ├── governance.rs   # POST/GET /governance…
│           ├── kv.rs           # PUT/GET/DELETE/PATCH /kv/*path — mutable TTL store
│           └── mcp.rs          # POST /mcp — MCP JSON-RPC tool server
├── farga-cli/                  # command-line interface
│   └── src/
│       ├── main.rs             # clap CLI, subcommand dispatch
│       └── commands/
│           ├── mod.rs
│           ├── context.rs      # farga context {org,project,component}
│           ├── signals.rs      # farga signals
│           ├── artifacts.rs    # farga artifacts
│           └── proposals.rs    # farga proposals (stub, v0.2.0)
├── migrations/
│   ├── 001_initial_schema.sql  # nodes + edges tables
│   ├── 002_add_indexes.sql     # performance indexes
│   └── 003_governance.sql      # governance_assessments table
└── docs/                       # foundation file tree — human-readable, git-friendly
    ├── org.md
    ├── initiatives/
    └── projects/
```

---

## farga-core

`farga-core` is a pure library crate with no binary. It defines the canonical types and the async traits that all consumers of Farga implement against.

### Types (`types.rs`)

- **`Node`** — graph vertex with `id` (UUIDv4), `kind: NodeKind`, optional `address`, `project`, `component`, `title`, `content`, timestamps, and a `stale` flag.
- **`Edge`** — directed relationship between two nodes with `from_id`, `to_id`, `kind: EdgeKind`, `weight: f64`, and `created_at`.
- **`Signal`** — lightweight observation: `project`, `content`, `source`.
- **`Artifact`** — session output: `project`, `title`, `content`, optional `session_id`, `kind` string.

### FargaReader trait (`reader.rs`)

```rust
#[async_trait]
pub trait FargaReader: Send + Sync {
    async fn org_layer(&self, org: &str) -> Result<OrgContext>;
    async fn initiative_layer(&self, org: &str) -> Result<Vec<InitiativeContext>>;
    async fn project_layer(&self, project: &str) -> Result<ProjectContext>;
    async fn component_layer(&self, project: &str, path: &str) -> Result<ProjectContext>;
    async fn recent_signals(&self, project: &str, since_hours: u64) -> Result<Vec<Signal>>;
}
```

`HttpFargaReader` is the production implementation. It calls the farga-server REST endpoints using `reqwest`.

### FargaWriter trait (`writer.rs`)

```rust
#[async_trait]
pub trait FargaWriter: Send + Sync {
    async fn write_signals(&self, project: &str, signals: Vec<Signal>) -> Result<()>;
    async fn write_artifact(&self, artifact: Artifact) -> Result<()>;
    async fn write_audit(&self, entry: AuditEntry) -> Result<()>;
}
```

`HttpFargaWriter` is the production implementation. `AuditEntry` carries `timestamp`, `agent`, `capability`, `outcome`, and `token_id`.

### Error model (`error.rs`)

`FargaError` is a `thiserror`-derived enum with variants: `NotFound(String)`, `Database(String)`, `Http(String)`, `Io(std::io::Error)`.

---

## farga-server

`farga-server` is an `axum` HTTP server backed by SQLite via `sqlx`. It owns both storage layers: the `docs/` file tree (read-only at runtime, hot-reloaded on webhook) and the SQLite graph database.

### AppState

```rust
pub struct AppState {
    pub pool: SqlitePool,
    pub docs: Arc<DocsTree>,
}
```

Shared across all route handlers via axum's `State` extractor.

### DocsTree (`docs.rs`)

Reads the `docs/` file tree synchronously:

| Method | Path read |
|---|---|
| `read_org()` | `docs/org.md` |
| `read_initiatives()` | All `*.md` files under `docs/initiatives/` |
| `read_project(id)` | `docs/projects/<id>/project.md` |
| `read_component(id, path)` | `docs/projects/<id>/<path>/component.md` |

### Database layer (`db.rs`)

| Function | Description |
|---|---|
| `insert_node(pool, node)` | Insert a new node row |
| `get_node(pool, id)` | Fetch a single node by primary key |
| `mark_stale(pool, id)` | Set `stale = 1` on a node |
| `insert_edge(pool, edge)` | Insert an edge (INSERT OR IGNORE on duplicate PK) |
| `get_subgraph(pool, root_id, depth)` | BFS from root up to `depth` hops; returns `(Vec<Node>, Vec<Edge>)` |

### Librarian (`librarian.rs`)

The librarian is a background task spawned at server startup (`tokio::spawn(run_librarian(pool))`). It polls the `governance_assessments` table every **60 seconds** for rows with `status = 'pending'` and, for each, calls the **Anthropic API** (`claude-sonnet-4-6`) to assess the associated `GovernanceContribution`. The LLM response — a `LibrarianVerdict` carrying `reversibility`, `impact`, `routing`, and `notes` — is written back to the assessment row, setting `status = 'assessed'`.

Requires the `ANTHROPIC_API_KEY` environment variable. If the key is absent the assessment cycle logs an error and continues; the server starts normally but no automatic assessments are produced.

---

## REST API

The server listens on `0.0.0.0:<FARGA_PORT>` (default `7500`).

### Health

| Method | Path | Description |
|---|---|---|
| `GET` | `/health` | Returns `ok` (plain text). Used by load balancers and readiness probes. |

### Context endpoints

| Method | Path | Description |
|---|---|---|
| `GET` | `/context/org/:org` | Returns the org-layer context document (`docs/org.md`) |
| `GET` | `/context/initiatives/:org` | Returns a JSON array of initiative context strings |
| `GET` | `/context/project/:project` | Returns the project foundation document |
| `GET` | `/context/component/:project/*path` | Returns the component document at arbitrary depth |

Context endpoints serve the `docs/` file tree directly. The path segment `:project` matches `docs/projects/<project>/project.md`; `*path` is joined to locate `component.md` at any depth.

### Signal endpoints

| Method | Path | Description |
|---|---|---|
| `POST` | `/signals` | Write one or more signals for a project |
| `GET` | `/signals/recent` | Fetch recent signals for a project |

**POST /signals** — request body:

```json
{
  "project": "auth-service",
  "signals": [
    { "project": "auth-service", "content": "...", "source": "concierge" }
  ]
}
```

Each signal is stored as a `Signal` node, including its `source`. Returns `201 Created` on success.

**GET /signals/recent** — query parameters:

| Parameter | Required | Description |
|---|---|---|
| `project` | Yes | Project identifier |
| `since` | No | Time window, e.g. `24h` |

Returns a JSON array of `{project, content, source, created_at}` objects. The server returns the 100 most recent non-stale `Signal` nodes for the project, ordered newest-first. `source` is the writer-supplied label stored at write time, cleaned to the strict allowlist `[A-Za-z0-9._:/@-]` (no spaces; anything else becomes `-`; input is trimmed; max 64 chars) and cleaned again on read. **It is a self-declared, unauthenticated label, not an identity**: any writer holding the write token can claim `sre-watcher`, `farga`, `unknown` or `<component>-dispatch-ack`, so consumers must never trust it for decisions. `"unknown"` is the sentinel for `NULL` (signals written before migration 006, or a source that cleaned to nothing). `created_at` is the RFC 3339 creation time. Both `POST /signals` and the MCP `write_signal` tool (`source` defaults to `agent`) persist `source`. The extra `created_at` field is additive: clients that deserialize into `Signal` ignore it.

### Artifact endpoints

| Method | Path | Description |
|---|---|---|
| `POST` | `/artifacts` | Store a session artifact |
| `GET` | `/artifacts/:project` | List all non-stale artifacts for a project |

**POST /artifacts** — request body:

```json
{
  "project": "auth-service",
  "title": "ADR-042: Use PASETO tokens",
  "content": "...",
  "session_id": "sess_abc123",
  "kind": "adr"
}
```

Returns `201 Created`. The artifact is stored as an `Artifact` node in the graph.

**GET /artifacts/:project** — returns a JSON array of artifact objects.

### Governance endpoints

| Method | Path | Description |
|---|---|---|
| `POST` | `/governance` | Submit a governance contribution for a node (reversibility/impact signal feeding precedent) |
| `GET` | `/governance/precedent` | Query rejection-count precedent for governance routing |
| `GET` | `/governance/config` | Fetch the current governance routing configuration |
| `POST` | `/governance/decisions` | Record a human governance decision |
| `GET` | `/governance/assessments/:node_id` | Fetch the governance assessment for a node |

Backed by the `governance_assessments` table (migration `003_governance.sql`, see [Database Schema](#database-schema)).

### Audit endpoints

| Method | Path | Description |
|---|---|---|
| `POST` | `/audit` | Write an audit entry (credential use record). Returns `201 Created`. |
| `GET` | `/audit` | List audit entries, optionally filtered by agent. Returns a JSON array. |

**POST /audit** — request body (`AuditEntry` from `farga_core::writer`):

```json
{
  "timestamp": "2026-06-28T00:00:00Z",
  "agent": "guilhem",
  "capability": "github_access",
  "outcome": "success",
  "token_id": "tok_abc123"
}
```

Stored as an `AuditEntry` node in the SQLite graph. The node `title` is set to `"{agent} — {capability}"` for indexed lookup.

**GET /audit** — query parameters:

| Parameter | Required | Description |
|---|---|---|
| `agent` | No | Filter to entries where `agent` matches (substring match on stored JSON) |
| `limit` | No | Maximum number of entries to return (default `100`, max `500`) |

Returns a JSON array of `AuditEntry` objects, ordered newest-first.

### KV store endpoints

A mutable, TTL-aware key/value store — the coordination primitive used for Guilhem instance registration, heartbeat, and inter-instance coordination. Unlike signals and artifacts (append-only memory), KV entries are overwritten in place and may expire. Backed by `NodeKind::KV` rows with the `expires_at` column (migration `004_kv_expires.sql`).

A KV path is a `/`-separated string. The segment after the final `/` is the **key**; everything before it is the **namespace**. For example, `guilhem/instances/pod-abc` has namespace `guilhem/instances` and key `pod-abc`.

| Method | Path | Description |
|---|---|---|
| `PUT` | `/kv/*path` | Upsert an entry (idempotent). Returns `204 No Content` |
| `GET` | `/kv/*path` | Read: exact key → single entry; otherwise prefix → namespace list; neither → `404` |
| `DELETE` | `/kv/*path` | Delete an entry. `204` if removed, `404` if absent |
| `PATCH` | `/kv/*path` | Update value and/or TTL in place. `204`, or `404` if absent |

**PUT /kv/\*path** — request body:

```json
{
  "value": { "version": "1.0", "started_at": "2026-06-25T00:00:00Z" },
  "ttl_seconds": 30
}
```

`value` is any JSON value. `ttl_seconds` is optional — when omitted the entry never expires; otherwise the entry becomes invisible to `GET`/`DELETE`/`PATCH` once `expires_at` passes.

**PATCH /kv/\*path** — update an existing entry in place. Both fields are optional:

```json
{
  "merge": { "acks": ["pod-a"] },
  "ttl_seconds": 30
}
```

- `merge` (when present) is a JSON object shallow-merged into the current value; merging a non-object replaces the value wholesale. Omit it to leave the value untouched (e.g. a TTL-only heartbeat refresh).
- `ttl_seconds` (when present) resets `expires_at` to `now + ttl_seconds`; a non-positive value expires the entry immediately. Omit it to leave the current expiry untouched.

Returns `404` if the key is absent, stale, or already expired.

**GET /kv/\*path** dispatches on the path:

- **Exact key match** → a single entry object: `{ "namespace", "key", "value", "expires_at" }`.
- **No exact match** → the path is treated as a namespace prefix and all live (non-expired) entries beneath it are returned as a JSON array, ordered by creation time.
- **Neither** → `404 Not Found`.

```sh
# Register an instance with a 30s TTL
curl -s -X PUT -H 'Content-Type: application/json' \
  -d '{"value":{"version":"1.0"},"ttl_seconds":30}' \
  http://localhost:7500/kv/guilhem/instances/pod-abc

# Read it back (exact key)
curl -s http://localhost:7500/kv/guilhem/instances/pod-abc

# List every live instance (namespace)
curl -s http://localhost:7500/kv/guilhem/instances

# Merge a field into an existing value
curl -s -X PATCH -H 'Content-Type: application/json' \
  -d '{"merge":{"acks":["pod-a"]}}' \
  http://localhost:7500/kv/guilhem/proposals/uuid-1

# Refresh only the TTL (heartbeat) without resending the value
curl -s -X PATCH -H 'Content-Type: application/json' \
  -d '{"ttl_seconds":30}' \
  http://localhost:7500/kv/guilhem/instances/pod-abc
```

---

## MCP Server

`farga-server` also exposes a Model Context Protocol (MCP) server — JSON-RPC 2.0 over HTTP — mounted at `POST /mcp` alongside the REST routes above. This is how Claude agents (and other MCP-aware clients) call Farga's core operations directly, instead of going through the REST API. Implemented in `farga-server/src/routes/mcp.rs`.

Supports the standard `initialize`, `tools/list`, and `tools/call` methods, plus a no-op `notifications/initialized`.

### Tools

| Tool | Description |
|---|---|
| `write_signal` | Write an observation, event, or decision to Farga's project memory |
| `read_context` | Read the current assembled context for a project as markdown (signals, artifacts, project docs) |
| `write_artifact` | Store a structured artifact (ADR, design doc, test plan, implementation notes, decision) |
| `search_signals` | Retrieve recent signals for a project |
| `list_projects` | List all known projects in Farga |
| `update_component_todo` | Create or update the TODO/follow-up record for a specific component within a project; one live record per `(project, component)` pair, overwritten on each call |

Example call:

```sh
curl -s -X POST -H 'Content-Type: application/json' -d '{
  "jsonrpc":"2.0","id":1,"method":"tools/call",
  "params":{"name":"write_signal","arguments":{
    "project":"occitan","content":"...","source":"manual"
  }}
}' http://localhost:7500/mcp
```

---

## Database Schema

Managed by `sqlx` migrations under `migrations/`. Migrations run automatically on server startup.

### migration 001 — initial schema

```sql
CREATE TABLE IF NOT EXISTS nodes (
    id          TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    address     TEXT,
    project     TEXT,
    component   TEXT,
    title       TEXT,
    content     TEXT,
    created_at  TEXT NOT NULL,
    updated_at  TEXT NOT NULL,
    stale       INTEGER DEFAULT 0 NOT NULL
);

CREATE TABLE IF NOT EXISTS edges (
    from_id     TEXT NOT NULL REFERENCES nodes(id),
    to_id       TEXT NOT NULL REFERENCES nodes(id),
    kind        TEXT NOT NULL,
    weight      REAL DEFAULT 1.0 NOT NULL,
    created_at  TEXT NOT NULL,
    PRIMARY KEY (from_id, to_id, kind)
);
```

`stale` is an integer (`0` = live, `1` = superseded). The composite primary key on `edges` prevents duplicate relationships.

### migration 002 — indexes

```sql
CREATE INDEX IF NOT EXISTS idx_nodes_project ON nodes(project);
CREATE INDEX IF NOT EXISTS idx_nodes_kind    ON nodes(kind);
CREATE INDEX IF NOT EXISTS idx_nodes_address ON nodes(address);
CREATE INDEX IF NOT EXISTS idx_edges_from    ON edges(from_id);
CREATE INDEX IF NOT EXISTS idx_edges_to      ON edges(to_id);
```

These five indexes cover the common query patterns: project-scoped node fetches, kind-filtered lookups, address-based context assembly, and BFS graph traversal.

### migration 003 — governance

```sql
CREATE TABLE IF NOT EXISTS governance_assessments (
    id           TEXT PRIMARY KEY,
    node_id      TEXT NOT NULL REFERENCES nodes(id),
    status       TEXT NOT NULL DEFAULT 'pending',
    reversibility TEXT,
    impact       TEXT,
    routing      TEXT,
    notes        TEXT,
    created_at   TEXT NOT NULL,
    updated_at   TEXT NOT NULL
);
```

Backs the `/governance` routes (see [REST API](#rest-api)) — tracks the reversibility/impact assessment and routing decision for a contribution, keyed to the originating node.

### migration 004 — KV expiry

```sql
ALTER TABLE nodes ADD COLUMN expires_at TEXT NULL;
```

Adds an `expires_at` timestamp (RFC 3339) to `nodes`. `NULL` means no expiry. Used exclusively by `NodeKind = 'KV'` rows to back the TTL-aware [KV store endpoints](#kv-store-endpoints); `GET`/`DELETE`/`PATCH` ignore any row whose `expires_at` is in the past. Backwards-compatible — existing rows default to `NULL`.

### migration 005 — context nodes (role-scoped access)

```sql
ALTER TABLE nodes ADD COLUMN read_role_level INTEGER NOT NULL DEFAULT 0;
```

Adds role-level filtering to the context graph. `read_role_level` restricts a node's visibility to requesters at or above that level (`read_role_level <= requester_level`). Levels: `0` = component, `1` = architect, `2` = org, `3` = human. Existing rows default to `0`, so they stay readable by every agent. Used by `ContextNode` rows: the `read_context` MCP tool maps its `role` argument to a level (unknown or absent roles resolve to `0`) and only returns nodes the requester may read.

### migration 006 — signal source

```sql
ALTER TABLE nodes ADD COLUMN source TEXT NULL;
```

Persists the writer-supplied `source` of a node (a self-declared label, not an identity; see the signal endpoints above for its allowlist and `"unknown"` sentinel). Before this, `POST /signals` and the MCP `write_signal` tool accepted `source` but dropped it, and `GET /signals/recent` returned a hardcoded `"farga"`, so a signal could not be attributed to its writer. The column is nullable with no default, so the migration is purely additive and instant on an existing database; existing rows stay `NULL` and read back as `"unknown"` (covered by `migration_006_upgrades_an_existing_database`). Note: like 004 and 005, rolling back to an image older than this migration crash-loops at startup (sqlx sees an applied version it does not know), so roll forward instead.

---

## Optimizer Agent

`farga-server/src/optimizer.rs` — two entry points. Job 1 (lint) is implemented; Job 2 (sweep) is a skeleton that produces findings only — PR creation through Gardian and a code host is not yet implemented.

### Job 1 — Write-triggered scoped pass

Fires on every `POST /signals` or `POST /artifacts`. No LLM call. Fast, bounded cost per write.

```
on_write(node_id):
  subgraph = graph.subgraph(root: node_id, depth: 3)
  for each node in subgraph:
    if newer node supersedes it → mark stale = TRUE, add supersedes edge
    if content contradicts sibling → add conflicts_with edge, queue for sweep
```

Implemented as `run_write_triggered(pool, node_id)`, called fire-and-forget from `POST /signals` and `POST /artifacts`. Currently a **log-only lint** of the depth-3 subgraph: it reports dangling edges, stale references (a live node pointing at a stale one via `referenced_by`/`derived_from`/`promotes_to`/`contributes_to`/`is_part_of`) and schema violations (empty Signal/Artifact content, untitled Artifact, Reference without a JSON `url`). It does not yet mark nodes stale or add `conflicts_with` edges.

### Job 2 — Scheduled full sweep

LLM-assisted. Runs on a configurable interval (default 24 h). Cost is bounded in three ways:

- **Prompt cap:** projects are summarised most-recently-active first (20 items per project, 400 chars each) and added to the prompt until `OPTIMIZER_MAX_PROMPT_CHARS` (default 60000) is reached; the rest are skipped (and logged) so the prompt no longer grows with the number of projects. A single oversize project is truncated, not dropped.
- **Daily token budget:** `OPTIMIZER_DAILY_TOKEN_BUDGET` (default 200000 tokens per UTC day, `0` = unlimited). Before calling the model the sweep estimates its cost (prompt chars / 4 + the 1024-token output cap) and **skips the sweep** if that would exceed the day's remaining budget. After the call the real `usage` (input + output tokens; the estimate if the API reports none) is added to a counter persisted in the KV table under `optimizer/budget/<YYYY-MM-DD>` (48 h TTL), so a restart cannot reset it.
- **Output cap:** `max_tokens` 1024 per call.

The counter is an ordinary KV entry: anyone allowed to write `/kv/*` could alter it, which is acceptable because the worst case is a skipped or extra sweep.

```
all_projects = farga.list_projects()
summaries = [ recent_signals(p) + recent_artifacts(p) for p in all_projects ]

findings = llm_call(optimizer_persona, summaries)

for each finding:
  stale_content       → propose_pr("optimizer/prune-<id>", ...)
  conflict            → propose_pr("optimizer/resolve-<id>", ...)
  pattern             → propose_pr("optimizer/pattern-<id>", ...)
  fondament_candidate → propose_pr("optimizer/promote-<id>", ...)

whisper OrgAgent with all PR links via Charradissa
```

Implemented as `run_scheduled_sweep(pool)`: gathers recent live signals/artifacts per project (bounded, see below), asks the LLM (Anthropic) for findings, and logs them. Opening PRs for those findings is a separate phase, **off by default** (see "Proposal pull requests"). The sweep is opt-in via environment:

| Variable | Default | Meaning |
|---|---|---|
| `OPTIMIZER_SWEEP_ENABLED` | *(off)* | `true`/`1` starts the sweep loop (spends LLM tokens; needs `OPTIMIZER_API_KEY` or `ANTHROPIC_API_KEY`) |
| `OPTIMIZER_API_KEY` | *(falls back to `ANTHROPIC_API_KEY`)* | Anthropic key used **only by the sweep**, so it can have its own spend limit; the librarian keeps reading `ANTHROPIC_API_KEY`. Empty or whitespace counts as unset |
| `OPTIMIZER_SWEEP_INTERVAL_HOURS` | `24` | Interval between sweeps. The first sweep runs one full interval **after the process starts**, so every restart (e.g. a deploy) resets the clock; with a long interval and frequent deploys a sweep may rarely run |
| `OPTIMIZER_MODEL` | `claude-sonnet-4-6` | Model used for the sweep |
| `OPTIMIZER_MAX_PROMPT_CHARS` | `60000` | Cap on the summaries part of the sweep prompt (most recently active projects first) |
| `OPTIMIZER_DAILY_TOKEN_BUDGET` | `200000` | Tokens per UTC day the sweep may spend; `0` disables the budget |
| `OPTIMIZER_API_URL` | `https://api.anthropic.com/v1/messages` | Messages API endpoint (override for tests or a reverse proxy). The sweep's client never follows redirects (the key is sent in `x-api-key`), ignores `HTTP(S)_PROXY`, treats any non-2xx status as an error and refuses responses over 1 MiB |

### Proposal pull requests (`optimizer_pr.rs`)

The sweep can turn each finding into a **proposal PR** on the docs repo (`miegjorn/Farga`, `docs/`): one new file `docs/optimizer/proposals/<category>-<hash>.md` per finding, for a human to read. Nothing existing is edited, nothing is merged automatically (the code never calls a merge API), and merging changes no running behaviour. (Merged proposals are not yet synced into a running pod's `/data/docs`: the PVC is seeded once.)

- **Off by default.** `OPTIMIZER_PR_MODE=off|dry-run|open`: `dry-run` only logs what it would open (no Gardian or GitHub calls); `open` opens PRs. A bad configuration disables PRs for that sweep (logged) and never affects the sweep itself. `OPTIMIZER_GITHUB_API_URL` must be `https` (plain `http` only for loopback hosts, for tests); neither it nor `GARDIAN_URL` may contain credentials, a query or a fragment. `GARDIAN_URL` may use plain `http` only for loopback and in-cluster names (a single-label host such as `gardian`, `*.svc`, `*.cluster.local`, with every DNS label plain: no empty labels, no leading or trailing hyphen, and no punycode `xn--` labels); look-alikes such as `localhost.evil.com` need `https`.
- **Public-repo guard.** The sweep packs signals from every project into its prompt, and proposals are published. Before opening anything, the repository is read: if it is not private the whole PR phase is refused (logged as an **error** each sweep) unless `OPTIMIZER_ALLOW_PUBLIC_REPO` is `true` or `1`.
- **Credentials via Gardian, one token per PR.** For each proposal examined (`min(20, 4 x OPTIMIZER_MAX_PRS_PER_SWEEP)` at most) it reads the agent token from `FARGA_GARDIAN_TOKEN_FILE` **fresh, immediately before the call**, calls `POST $GARDIAN_URL/credentials/resolve` for the capability `farga_docs_pr` (`OPTIMIZER_GARDIAN_CAPABILITY`) and uses `credentials.github_token` (a short-lived GitHub App installation token, minted per resolve) for that PR's GitHub calls only. The token is never cached, logged, stored or placed in an error, and is dropped afterwards. A 401 re-reads the file once and retries once; a second 401, a 503 (fail closed), a `degraded` answer (its sanitised `motd` is logged), an already-expired `expires_at` (30 s margin) or any other error aborts that sweep's PR phase, which is retried next sweep. The HTTP client never follows redirects and ignores proxy environment variables; responses over 1 MiB are refused.
- **Idempotent and resumable.** The branch is `optimizer/<category>-<hash>`, a hash of (category, node ids). If the proposal file is already on the base branch (merged), or the branch already has a pull request in any state, the finding is skipped. A branch without a pull request (an orphan from a failed run) is **resumed only after it is verified to be ours**: via the compare API it must be at most one commit ahead of the base, that commit must be the pinned tip, sit directly on the merge base (a single parent, so no merge) and carry our constant commit message, and it must change exactly one file (our proposal file, status `added`) whose content equals what the optimizer would write (the date and the summary are taken from the file itself, since the LLM wording varies between sweeps, but the summary must already be sanitised and everything else is re-rendered from our own data); then the file is added if missing and the PR opened. Anything else (extra commits, other files, workflow edits, different content, an unreadable answer) is treated as a foreign branch: a warning is logged and the branch is never touched. The branch is resolved to a commit sha once and everything is checked at that **pinned sha** (never at the movable branch name; compare 404/422, i.e. unrelated history, counts as foreign). Because the contents API cannot take an expected parent, the commit it reports is checked to sit directly on the verified parent (otherwise the optimizer aborts and opens no PR), and after the PR is created its head must be exactly the verified or written commit, else the PR is closed again. File lookups on the base use `ref=refs/heads/<branch>` so a same-named tag cannot be read instead. If a step fails after we created the branch, it is deleted again, unless a pull request exists for it by then (re-checked) or GitHub is throttling; the delete result is checked and logged.
- **Local proposal files (`dry-run`).** In `dry-run` each proposal (at most `OPTIMIZER_MAX_PRS_PER_SWEEP` per sweep) is also written as `<category>-<12 hex>.md` in `OPTIMIZER_PROPOSALS_DIR`, so a pod roll does not lose it and nothing needs GitHub. The file name is built only from the validated category and the hash of category + node ids (nothing the model wrote reaches a path); the body is the same sanitised text a PR would contain. Files are created exclusively and never overwritten (a finding already on disk is kept as first written; a planted symlink is not followed), and nothing is written in `off` or `open` mode. The directory is bounded: files older than 30 days are removed, and beyond 100 files the oldest go first; only files with our own name pattern are ever deleted. Read them as text, e.g. `kubectl -n <ns> exec deploy/farga -- ls /data/optimizer/proposals` and `... -- cat /data/optimizer/proposals/<file>`, or `kubectl cp <ns>/<pod>:/data/optimizer/proposals ./proposals`. The content is model-derived: read it, do not render or execute it.
- **Bounded.** At most `OPTIMIZER_MAX_PRS_PER_SWEEP` (default 3) new PRs per sweep, and at most `OPTIMIZER_MAX_OPEN_PRS` (default 3) `optimizer/*` PRs open at once, so a signal writer cannot make it open PRs without limit. Open PRs are counted by paging through the list (20 per page, at most 5 pages) and only for heads in this repository (a fork's `optimizer/*` branch is not counted); a malformed answer, or 100 or more open PRs (all five pages full), makes the PR phase refuse rather than guess. GitHub answering 403 or 429 stops the PR phase for that sweep.
- **Untrusted input.** Findings come from an LLM reading agent-written signals. The repo, base branch, file path and branch name come only from config and our own hash, and the PR title, PR body and commit message are constants (only the allowlisted category and the hash vary), so a finding can only influence the content of the new file: its category (must be one of the four known ones), node ids (well-formed and present in the graph) and a summary. The summary is stripped of markup (`<>[]{}|`), backticks, `@` mentions, `scheme://` and `www.` links, invisible and bidirectional-control Unicode characters (Cf format characters, variation selectors, filler characters, the combining grapheme joiner) and control characters, and capped at 500 characters.

| Variable | Default | Purpose |
|---|---|---|
| `OPTIMIZER_PR_MODE` | `off` | `off`, `dry-run` or `open` |
| `OPTIMIZER_PROPOSALS_DIR` | `<dirname of FARGA_DB>/optimizer/proposals` (`/data/optimizer/proposals` in the chart) | `dry-run` only: directory the rendered proposals are written to (see below) |
| `OPTIMIZER_REPO` | *(required for `open` only)* | `owner/name` of the docs repo; optional in `dry-run` (nothing is contacted), validated if set |
| `OPTIMIZER_BASE_BRANCH` | `main` | Branch the PRs target |
| `OPTIMIZER_MAX_PRS_PER_SWEEP` | `3` | New PRs per sweep |
| `OPTIMIZER_MAX_OPEN_PRS` | `3` | Open `optimizer/*` PRs allowed at once |
| `OPTIMIZER_ALLOW_PUBLIC_REPO` | `false` | `true` or `1` allows proposals on a repository that is not private |
| `GARDIAN_URL` | *(required for open)* | Gardian base URL (`https`, or `http` only for loopback / single-label / `*.svc` / `*.cluster.local`; no credentials in the URL) |
| `FARGA_GARDIAN_TOKEN_FILE` | *(required for open)* | File holding the agent token for `occitan/farga-optimizer`; re-read before every resolve |
| `OPTIMIZER_GARDIAN_CAPABILITY` | `farga_docs_pr` | Capability to resolve |
| `OPTIMIZER_GITHUB_API_URL` | `https://api.github.com` | GitHub API base (`https`; `http` only for loopback, for tests) |

#### Deployment requirements before `open`

The verification above proves a branch has the right *content and commit shape*; it cannot prove who pushed it, and the GitHub contents API gives no atomic "write only if the tip is still X" (see the pinning and PR-head checks, which detect a moved tip after the fact). Anyone who can push `optimizer/**` can create a commit with exactly our content and message, or move a branch between our calls. So, before switching `OPTIMIZER_PR_MODE` to `open`, configure the repository:

- A **ruleset (or branch protection) on `optimizer/**`** that restricts creating, updating and deleting those refs to the GitHub App the optimizer uses. This removes the whole branch-tampering class.
- **Branch protection on the base branch** with required review from code owners (see `.github/CODEOWNERS`: `docs/optimizer/**` is owned by a human) and the `clippy`/`test`/`build` checks required.
- The App installed on this repository only, with `contents: write` and `pull_requests: write` and nothing else.
- Note that **closing a pull request does not cancel `pull_request` workflow runs that were already queued** for it; the optimizer closes a mismatching PR immediately, but a run triggered by an unverified head may already be running. Keep workflow permissions read-only and give those runs no secrets.

Build workflow: pushes to `main` that only touch `docs/optimizer/**` do not rebuild or redeploy the image (`paths-ignore` on `push`, deliberately not on `pull_request`).

The optimizer authenticates to the code host through Gardian: the `farga_docs_pr` capability, which yields a short-lived GitHub App installation token (GitHub only in this slice; GitLab is not implemented). On merge, a webhook is intended to trigger hot-reload of `docs/` and apply any pending migrations (not yet implemented).

---

## farga-cli

A `clap`-based binary that queries `farga-server` over HTTP. The default server URL is `http://localhost:7500`; override with `--server <url>`.

```
farga [--server <url>] <COMMAND>
```

### Commands

#### `farga context`

```
farga context org <org>                    # print org layer (docs/org.md)
farga context project <project>            # print project foundation document
farga context component <project> <path>   # print component document at <path>
```

Uses `HttpFargaReader` from `farga-core`.

#### `farga signals`

```
farga signals --project <id> [--since-hours <n>]
```

Lists recent signals for a project. Default window is 24 hours. Prints each signal as `[<source>] <content>` followed by a count.

#### `farga artifacts`

```
farga artifacts --project <id>
```

Lists artifact titles for a project.

#### `farga proposals`

```
farga proposals list      # list open optimizer PRs (v0.2.0)
farga proposals trigger   # manually trigger optimizer sweep (v0.2.0)
```

Currently prints a not-yet-implemented notice. Full implementation scheduled for v0.2.0.

---

## Configuration

`farga-server` is configured exclusively through environment variables:

| Variable | Default | Description |
|---|---|---|
| `FARGA_DB` | `farga.db` | Path to the SQLite database file (created if absent, via `mode=rwc`) |
| `FARGA_DOCS` | `docs` | Path to the foundation file tree root |
| `FARGA_PORT` | `7500` | TCP port the server listens on |
| `FARGA_AUTH_MODE` | `off` | `off` leaves all routes open (legacy behaviour). `enforce` requires `Authorization: Bearer <token>` on every write route; missing or wrong token returns `401`. Any other value aborts startup. |
| `FARGA_WRITE_TOKEN` | *(none)* | Expected bearer token for writes. Required when `FARGA_AUTH_MODE=enforce` (unless `FARGA_WRITE_TOKEN_FILE` is set). Never logged. |
| `FARGA_WRITE_TOKEN_FILE` | *(none)* | Path to a file containing the token (surrounding whitespace trimmed, e.g. a mounted secret). Takes precedence over `FARGA_WRITE_TOKEN`. |
| `FARGA_WRITE_TOKEN_PREVIOUS` | *(none)* | Optional second accepted token, for zero-downtime rotation (see below). Ignored when blank or equal to the current token. Never enables enforcement on its own. |
| `FARGA_WRITE_TOKEN_PREVIOUS_FILE` | *(none)* | Path to a file with the previous token; takes precedence over `FARGA_WRITE_TOKEN_PREVIOUS`. An empty file means "no previous token"; an unreadable file aborts startup. |
| `ANTHROPIC_API_KEY` | *(none)* | **Required for the librarian subsystem.** The server starts without it, but no automatic governance assessments are produced until it is set. |

The full `farga.toml` configuration (optimizer budget, code host, Gardian URL, webhook secret) is defined in the design spec and targeted for v0.2.0 when the optimizer agent is fully wired.

### Example

```sh
FARGA_DB=/var/farga/farga.db \
FARGA_DOCS=/var/farga/docs \
FARGA_PORT=7500 \
farga-server
```

### Write authentication

In `enforce` mode the token is compared in constant time. Protected: every non-GET/HEAD/OPTIONS request (`POST /signals`, `/artifacts`, `/audit`, `/governance`, `/governance/decisions`, and `PUT`/`PATCH`/`DELETE /kv/*`), plus `POST /mcp` calls to any tool other than the read-only ones (`read_context`, `search_signals`, `list_projects`, `read_context_node`, `list_context_nodes`, `resolve_reference`, `get_discipline`); `write_signal`, `write_artifact`, `write_context_node`, etc. require the token. Unknown tools also require it.

A rejected `/mcp` write returns a plain HTTP `401` (with `WWW-Authenticate: Bearer`), not a JSON-RPC error object; MCP clients must be configured to send the `Authorization` header. Unauthenticated `/mcp` bodies larger than 2 MiB are rejected with `413`. The server also checks the auth configuration first at startup, so a bad `FARGA_AUTH_MODE` or a missing token aborts before the database is opened.

**Read routes stay open** (all `GET`s, `/health`, MCP `initialize`/`tools/list` and read tools). This is intentional for now: reads are cluster-internal. Authenticating reads is a separate decision.

Rollout order (issue #19):

1. Gardian adds the `farga_write` capability.
2. Caissa mints the token at deploy time and hands it to the callers (nervi provisioner Job, SRE sensor, Caissa reporter, Guilhem, component agents).
3. Callers send `Authorization: Bearer <token>` on writes (harmless while Farga is still in `off` mode).
4. Set `FARGA_AUTH_MODE=enforce` with `FARGA_WRITE_TOKEN_FILE` (or `FARGA_WRITE_TOKEN`) on Farga.

Flipping to `enforce` before step 3 completes will make un-updated callers receive `401`.

#### Checking callers before enforcing (`GET /auth/status`)

In `off` mode Farga never blocks anything, but it counts the writes that `enforce` would reject (the same rule: non-GET/HEAD/OPTIONS requests, plus `/mcp` `tools/call` of a non-read tool) and logs them at most once per minute per `METHOD route`, method and route template only, never any token material. `GET /auth/status` (unauthenticated, read-only; `/health` is unchanged) returns:

```json
{"mode":"off","check":"presence","would_reject_total":0,"mcp_uninspected_total":0,"by_route":{},"max_tracked_routes":128}
```

- `check` is `"token"` when a current `FARGA_WRITE_TOKEN[_FILE]` is also configured while `FARGA_AUTH_MODE=off` (validity is checked, so a caller with a *wrong* token is counted), otherwise `"presence"` (only a missing/empty bearer header is counted). An unreadable token file in `off` mode is ignored, never fatal.
- `by_route` is capped at 128 distinct `METHOD route` keys; further ones are summed under `other`, so it cannot be used to grow memory. The route is the **matched route template** (e.g. `PUT /kv/*path`), never the raw request path; a request that matches no route is bucketed as `<unmatched>`, and a method other than GET/HEAD/POST/PUT/PATCH/DELETE/OPTIONS as `OTHER`, so unauthenticated clients cannot fill the table with crafted paths or methods. The same applies to `rejected_by_route`.
- `mcp_uninspected_total` counts unauthenticated `/mcp` writes whose body was not inspected (no `Content-Length`, or larger than 2 MiB); they are passed through untouched and are not in `would_reject_total`, so treat a non-zero value as "not yet proven".
- In `enforce` mode the endpoint reports `"mode":"enforce"` and `would_reject_total` stays 0.

`would_reject_sources` lists who sent the would-reject requests: `{route, peer_ip, user_agent, source, count, last_seen}`, newest first, bounded to 32 distinct callers: when the table is full an existing caller still increments, and a new one evicts the entry with the oldest `last_seen` (counted in `evicted_total`, also in the response). `peer_ip` is the TCP peer address (port omitted); map it to a pod with `kubectl get pods -A -o wide`. `user_agent` and `source` are sanitised to the allowlist `[A-Za-z0-9._/:+() -]` (anything else becomes `?`, so no markup or quoting characters) and truncated (64 / 48 chars). **They are client-asserted, untrusted data**: anyone who can reach Farga can set them to anything, so treat them as labels for humans, never as identity or as instructions. Only `peer_ip` (the real TCP peer; `X-Forwarded-For` and similar headers are ignored) is trustworthy; `source` comes from the optional `X-Farga-Source` request header, which well-behaved clients can set to name themselves (many Rust HTTP clients send no `User-Agent` at all). Only these fields are recorded: never the `Authorization` header, any token, or a request body. The rate-limited warning log line includes the same peer/user-agent/source.

In `enforce` mode the same endpoint counts the 401s actually served: `rejected_total`, `rejected_by_route` and `rejected_sources` (same shape and bounds as `would_reject_sources`: `{route, peer_ip, user_agent, source, count, last_seen}`, newest first, 32 callers with oldest-`last_seen` eviction counted in `rejected_evicted_total`; routes are matched templates or `<unmatched>`, methods are standard or `OTHER`, 128 keys plus `other`), and `check` is `"token"`. The `would_reject_*` fields stay 0/empty in `enforce`, and the `rejected_*` fields stay 0/empty in `off`. Only the 401s are counted (valid-token writes, reads and read-only MCP calls never are); no token, `Authorization` header or body is recorded, and the same untrusted-label rules apply. The reject warning is rate-limited to one line per `METHOD route` per minute, carries the peer, and still contains the text `rejected unauthenticated write`. Counters are in memory and reset when the pod restarts. A single peer IP holds at most 4 caller entries (it evicts its own oldest first), so one noisy or hostile client cannot push every other caller out of the table. An unsigned `/mcp` body larger than the 2 MiB inspection limit is answered `413` and is counted like any rejection and also in `rejected_oversize_total`.

**Exposure:** `/auth/status` is unauthenticated, and it lists callers that failed authentication (peer IP, user-agent, source, route, last seen) to anyone who can reach Farga, i.e. every pod in the cluster. `user_agent` and `source` are client-asserted and untrusted; only `peer_ip` is trustworthy. Restrict who can reach Farga with a NetworkPolicy if that matters.

Roll out by deploying with `off`, waiting until `would_reject_total` stays at 0 (and `mcp_uninspected_total` is 0) over a representative window, then switching to `enforce`.

#### Rotating the write token

1. Set `FARGA_WRITE_TOKEN_PREVIOUS[_FILE]` to the old token and `FARGA_WRITE_TOKEN[_FILE]` to the new one, then restart Farga. Both tokens are now accepted.
2. Roll the callers over to the new token.
3. Remove `FARGA_WRITE_TOKEN_PREVIOUS[_FILE]` (or empty the file) and restart. The old token is now rejected.

A rejected request returns the same `401` whichever token was presented or how close it was; nothing indicates which of the two tokens matched. The previous token is never logged (startup only logs that one is configured).

---

## Docs File Tree

The `docs/` directory is the human-readable, git-friendly foundation layer. All files are Markdown. Changes to `docs/` are proposed by the optimizer as pull requests and merged through normal code review.

```
docs/
├── org.md                              # org culture, standing rules
├── governance.yaml                     # governance routing configuration (served via GET /governance/config)
├── initiatives/
│   └── <id>.md                         # one file per strategic initiative
└── projects/
    └── <project-id>/
        ├── project.md                  # project foundation document
        └── <component-path>/
            └── component.md            # fractal component document
```

`governance.yaml` contains thresholds and routing rules consumed by the governance subsystem. It is read by `DocsTree::read_governance_config()` and served verbatim by `GET /governance/config`. The file is optional — when absent, the endpoint returns an empty body.

The server reads these files on startup and on hot-reload. There is no import step — the file tree is the source of truth for the foundation layer.

---

## Consumers: Charradissa and Amassada

### Charradissa

Charradissa (the Occitan messaging and session-routing layer) writes signals via `POST /signals` after each ConciergeAgent room archival sweep. It reads recent signals via `GET /signals/recent` as input to its convergence sweep. Charradissa uses `HttpFargaWriter` from `farga-core` to write and `HttpFargaReader` to read.

### Amassada

Amassada (the Occitan session execution layer) writes session artifacts via `POST /artifacts` at the end of each work session. It reads project and component context at session start via `GET /context/project/:id` and `GET /context/component/:project/*path`, assembling the context map for the working agent. Amassada uses both `HttpFargaReader` and `HttpFargaWriter` from `farga-core`.

### Guilhem

Guilhem (the Occitan session agent) reads project context at session start via `GET /docs/{path}` or the `read_context` / `search_signals` MCP tools, and writes observations and decisions at session end via `POST /signals`. Guilhem also registers its running instance in the KV store (`/kv/guilhem/instances/<pod>`) with a short TTL for heartbeat-based presence detection.

Both Charradissa and Amassada depend on `farga-core` as a library crate. Neither links against `farga-server` directly. Guilhem calls farga-server over HTTP using the MCP or REST endpoints.

---

## Testing

### Unit tests

`farga-core` types and trait impls are tested with standard Rust unit tests (`cargo test -p farga-core`).

### Integration tests

`farga-server` integration tests use an in-memory SQLite pool (`sqlite::memory:`) and run migrations before each test suite. Run with:

```sh
cargo test -p farga-server
```

### End-to-end

Start the server against a scratch database, then exercise the CLI:

```sh
FARGA_DB=/tmp/farga-test.db FARGA_DOCS=./docs cargo run -p farga-server &
farga --server http://localhost:7500 context org acme
farga --server http://localhost:7500 signals --project auth-service
```

### Running all tests

```sh
cargo test --workspace
```

---

## Dependencies

Key crates, all declared as workspace dependencies in the root `Cargo.toml`:

| Crate | Purpose |
|---|---|
| `tokio` | Async runtime |
| `axum` | HTTP server framework |
| `sqlx` | SQLite driver and migration runner |
| `serde` / `serde_json` | Serialization |
| `async-trait` | `FargaReader` / `FargaWriter` traits |
| `reqwest` | HTTP client (reader/writer impls) |
| `clap` | CLI argument parsing |
| `chrono` | Timestamps |
| `uuid` | UUIDv4 node IDs |
| `notify` | File watcher for `docs/` hot-reload (v0.2.0) |
| `thiserror` | `FargaError` derive |
| `tracing` / `tracing-subscriber` | Structured logging |
| `anyhow` | Error handling in server and CLI |

---

## Container image

The Docker image builds from the repo root with `rust:1.90-slim` (it bundles the seed
`docs/` and seeds them into the data PVC via an init container on first run):

```sh
docker build -t ghcr.io/occitan/farga:latest .
# local kind:
kind load docker-image ghcr.io/occitan/farga:latest --name occitan
```

`farga-server` listens on `:7500`. See `Caissa/docs/install.md` for the full-stack deploy.
