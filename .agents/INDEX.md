# Repository Index

- **`README.md`**: Project overview, `academicOps` framework role, CLI and Docker usage, interface diagrams, tool summary, environment variables, and development checks.
- **`AGENTS.md` / `GEMINI.md`**: Agent entry points importing `@.agents/CORE.md`.
- **`.agents/CORE.md`**: Developer and agent reference — canonical source pointers, fail-fast rules, core invariants, Cargo dev workflow, hermetic testing policy, and public hygiene rules.
- **`docs/ARCHITECTURE.md`**: System architecture — SQLite WAL + FTS5 schema, `vectors.sq8` quantization, hybrid retrieval, read-only `/fulltext` sync guard, scope boundary, multi-library profiles, MCP protocol/tool surface, and OpenTelemetry.
- **`docs/DEPLOYMENT.md`**: Container distribution (`ghcr.io/nicsuzor/zotmcp`), bind/volume setup, and compose configuration.
- **`docs/ingestion-routes.md`**: Scholarly source-class route viability matrix for `ingest_work`.
- **`docs/ingestion-test-cases.md`**: Fixed 18-case ingestion and deduplication matcher benchmark specification (`T01`–`T08`, `M1`–`M6`, `N1`–`N4`).
- **`docs/decisions/citation-key-betterbibtex.md`**: Decision record on Zotero native `citationKey` field vs `Extra` and BetterBibTeX.
- **`Cargo.toml` / `Cargo.lock`**: Rust package manifest (authoritative crate version and dependencies) and lockfile.
- **`src/`**: Rust library and binary source (`zotmcp`).
- **`tests/`**: Hermetic integration, benchmark, protocol/OTel, and repository-hygiene tests (including `repo_hygiene_and_stdio_purity.rs`).
- **`deploy/Dockerfile`**: Multi-stage non-root distroless container build.
- **`.github/workflows/`**: CI (`ci.yml`), container build/push (`build.yml`), and `@claude` assistant workflow (`claude.yml`).
- **`.github/agents/pr-reviewer.agent.md`**: PR review protocol for Rust changes.
