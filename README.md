# ZotMCP

ZotMCP lets an AI assistant search, read, and add to a [Zotero](https://www.zotero.org) reference library. It keeps a local copy of the library's records and full text so searches are fast, and it is for researchers who want their assistant to work from their own references.

It is a single Rust program that speaks the Model Context Protocol (MCP), the standard way AI assistants call external tools.

ZotMCP is the Zotero reference-library MCP server in the [academicOps](https://github.com/nicsuzor/academicOps) framework (and also works standalone with any MCP client). It provides deterministic library search, full-text reading, OpenAlex lookups, and library write tools, leaving literature-discovery workflows and scholarly judgment to the client or framework (see the scope boundary in [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md#scope-boundary-no-literature-discovery-orchestration-in-zotmcp)).

## Run it

Build from source (Rust stable):

```bash
cargo build --release --locked
./target/release/zotmcp serve --transport stdio                    # MCP over standard input and output
./target/release/zotmcp serve --transport http --bind 127.0.0.1:8080
./target/release/zotmcp sync --once                                # one sync pass, then exit
```

Or run the published container, which serves HTTP:

```bash
docker run --rm -p 8024:8024 -v zotmcp-data:/data \
  -e ZOTMCP_DB_PATH=/data/zotmcp.db \
  -e ZOTERO_API_KEY=... -e ZOTERO_LIBRARY_ID=... -e ZOTERO_LIBRARY_TYPE=group \
  ghcr.io/nicsuzor/zotmcp:latest serve --transport http --bind 0.0.0.0:8024
```

To use it from a desktop MCP client, register the command `zotmcp serve --transport stdio` with the environment variables below. For HTTP, point the client at `http://<host>:<port>/mcp`.

## How the interfaces work

The server has one MCP endpoint and a health check. Tools answer from the local index where they can and call outside services only when they need to.

```mermaid
flowchart LR
    client["AI assistant or MCP client"]

    subgraph zot["ZotMCP"]
        stdio["Standard input and output"]
        http["POST /mcp"]
        health["GET /health and /healthz"]
        read["Read tools"]
        write["Write tools"]
        sync["Background sync"]
        index[("Local index: SQLite and vector file")]
    end

    zotero["Zotero API"]
    catalogues["Public catalogues such as Crossref and OpenAlex"]
    embed["Embedding provider"]

    client --> stdio
    client --> http
    client --> health
    stdio --> read
    http --> read
    stdio --> write
    http --> write
    read --> index
    read -->|"GET only by default"| zotero
    read -.->|"optional"| embed
    read --> catalogues
    write -->|"create and update"| zotero
    write --> catalogues
    write --> index
    sync -->|"GET only by default"| zotero
    sync --> index
    sync -.->|"optional"| embed
```

MCP methods handled: `server/discover`, `initialize`, `ping`, `tools/list`, `tools/call`, `prompts/list`, and the `tasks/*` methods for long-running calls. Protocol revisions `2026-07-28`, `2025-11-25`, and `2025-06-18` are accepted. The HTTP server has no login of its own, so bind it to a trusted address.

| Tool | Writes to Zotero? | What it does |
| --- | --- | --- |
| `search_library` | No | Searches the local index by meaning, by keyword, and by exact fields such as title or DOI, and merges the results. |
| `get_item` | No | Returns one item's details, citation, collections, attachments, and notes. |
| `read_fulltext` | No (see below) | Reads or searches the text of an item's PDF, a page range at a time. |
| `list_collections` | No | Lists the library's collections. |
| `library_status` | No | Reports how much is indexed and how current the sync is. |
| `query_openalex` | No | Looks up works, citations, and authors in the OpenAlex catalogue. |
| `ingest_work` | Yes | Finds a work's details from a DOI, ISBN, URL, or title, checks for duplicates, and creates the item (with an open-access PDF if one is found). |
| `update_item` | Yes | Changes fields, tags, or collections on an existing item. |
| `attach_pdf` | Yes | Uploads a PDF to an item and indexes its text. |
| `add_note` | Yes | Adds a note to an item. |

### What reads and what writes

Background sync and `read_fulltext` only read from Zotero. They download records, Zotero's stored full text, and PDF files, then extract and index text locally. The one exception is opt-in: with `ZOTMCP_SYNC_WRITEBACK_FULLTEXT=true`, text that ZotMCP extracts from a PDF is also saved back to Zotero's full-text store. It is off by default.

Otherwise the only things that write to Zotero are the four write tools above, and only when a client calls them. No tool deletes items.

```mermaid
sequenceDiagram
    participant C as MCP client
    participant Z as ZotMCP
    participant I as Local index
    participant A as Zotero API

    C->>Z: POST /mcp tools/call read_fulltext
    Z->>I: Look up stored text
    alt Text already indexed
        I-->>Z: Pages
    else Not indexed yet
        Z->>A: GET full text or PDF file
        A-->>Z: Text or PDF
        Z->>I: Store extracted pages
    end
    Z-->>C: Requested pages
```

## Configuration

Settings come from environment variables.

| Variable | Purpose |
| --- | --- |
| `ZOTERO_API_KEY` | Zotero API key. A read-only key is enough unless you use the write tools. |
| `ZOTERO_LIBRARY_ID` | The library's numeric ID. |
| `ZOTERO_LIBRARY_TYPE` | `group` (default) or `user`. |
| `ZOTMCP_MODE` | `cloud` (default, the Zotero web API), `local` (the Zotero desktop app on the same machine), or `offline` (no contact with Zotero). |
| `ZOTMCP_DB_PATH` | SQLite database file. Default `./data/zotmcp.db`. |
| `ZOTMCP_VECTORS_PATH` | Vector file. Defaults to `vectors.sq8` beside the database. |
| `ZOTMCP_SYNC_WRITEBACK_FULLTEXT` | `true` lets sync and `read_fulltext` save extracted text back to Zotero. Default `false`. |
| `ZOTMCP_PROFILES_JSON` | Optional JSON describing more than one library. Tools take a `library` argument to choose between them. |
| `EMBEDDER_PROVIDER`, `EMBEDDER_API_KEY` | Optional. `voyage`, `gemini`, or `openai`, to enable search by meaning. Without one, search uses keywords and exact fields. |
| `MISTRAL_API_KEY` | Optional. Text recognition for scanned PDFs. |
| `OPENALEX_API_KEY`, `UNPAYWALL_EMAIL` | Optional credentials for the catalogue lookups. |
| `OTEL_EXPORTER_OTLP_ENDPOINT` | Optional. Where to send OpenTelemetry traces. |

Logs always go to standard error, so standard output carries only protocol messages.

## Development

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

The tests use local mock servers and never contact Zotero or any other outside service.

## Documentation

- [AGENTS.md](AGENTS.md) / [.agents/INDEX.md](.agents/INDEX.md) — Agent entry point, developer reference, and repository layout index
- [docs/ARCHITECTURE.md](docs/ARCHITECTURE.md) — Storage, hybrid search, sync guard, scope boundaries, MCP `2026-07-28` surface, and OpenTelemetry internals
- [docs/DEPLOYMENT.md](docs/DEPLOYMENT.md) — GHCR container distribution, volume permissions, and compose deployment
- [docs/ingestion-routes.md](docs/ingestion-routes.md) — Scholarly source-class route viability
- [docs/ingestion-test-cases.md](docs/ingestion-test-cases.md) — 18-case scholarly ingestion and deduplication benchmark
- [docs/decisions/citation-key-betterbibtex.md](docs/decisions/citation-key-betterbibtex.md) — Zotero native `citationKey` vs `Extra` and BetterBibTeX decision record

## Licence

MIT.
