# Repository Index

- **`README.md`**: Project overview, v2.0.0 features, CLI usage, environment variables, MCP client setup, and tool reference.
- **`AGENTS.md` / `GEMINI.md`**: Agent entry points importing `@.agents/CORE.md`.
- **`.agents/CORE.md`**: Developer and agent reference — fail-fast rules, Rust v2 architecture, CLI surface, 10-tool MCP `2026-07-28` catalogue, Cargo dev workflow, and hermetic testing policy.
- **`docs/ARCHITECTURE.md`**: Detailed v2.0.1 architecture — SQLite WAL + FTS5 schema, `vectors.sq8` quantization, hybrid retrieval, read-only `/fulltext` sync guard, scope boundary, multi-library profiles, MCP `2026-07-28` 10-tool surface, and Stage 3 OpenTelemetry.
- **`docs/DEPLOYMENT.md`**: Generic GHCR container distribution (`ghcr.io/nicsuzor/zotmcp`), volume permissions, and compose configuration.
- **`docs/ingestion-routes.md`**: Scholarly source-class route viability matrix for `ingest_work`.
- **`docs/ingestion-test-cases.md`**: Fixed 18-case ingestion and deduplication matcher benchmark specification (`T01`–`T08`, `M1`–`M6`, `N1`–`N4`).
- **`docs/decisions/citation-key-betterbibtex.md`**: Decision record on Zotero native `citationKey` field vs `Extra` and BetterBibTeX.
- **`Cargo.toml` / `Cargo.lock`**: Rust package manifest and locked dependency graph (`zotmcp` v2.0.0).
- **`src/`**: Rust library and binary source (`zotmcp`).
- **`tests/`**: Integration and repository-hygiene tests (hermetic mock-server tests and `repo_hygiene_and_stdio_purity.rs`).
- **`deploy/Dockerfile`**: Multi-stage non-root distroless container build (`< 50 MB`).
- **`.github/workflows/`**: CI (`ci.yml`), container build/push (`build.yml`), and automated assistant workflows.
- **`.github/agents/pr-reviewer.agent.md`**: PR review protocol for Rust changes.
