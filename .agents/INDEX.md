# Repository Index

- **`README.md`**: Project overview, v2.0.0 features, CLI usage, environment variables, MCP client setup, and tool reference.
- **`AGENTS.md` / `GEMINI.md`**: Agent entry points importing `@.agents/CORE.md`.
- **`.agents/CORE.md`**: Developer and agent reference — fail-fast rules, Rust v2 architecture, CLI surface, 10-tool MCP `2026-07-28` catalogue, Cargo dev workflow, and hermetic testing policy.
- **`docs/ARCHITECTURE.md`**: Detailed v2.0.0 architecture — SQLite WAL + FTS5 schema, `vectors.sq8` quantization, 3-arm hybrid retrieval, two-tier `/fulltext` pipeline, multi-library profiles, MCP `2026-07-28`, and Stage 3 OpenTelemetry.
- **`Cargo.toml` / `Cargo.lock`**: Rust package manifest and locked dependency graph (`zotmcp` v2.0.0).
- **`src/`**: Rust library and binary source (`zotmcp`).
- **`tests/`**: Integration and repository-hygiene tests (hermetic mock-server tests and `repo_hygiene_and_stdio_purity.rs`).
- **`deploy/Dockerfile`**: Multi-stage non-root distroless container build (`< 50 MB`).
- **`.github/workflows/`**: CI (`ci.yml`), container build/push (`build.yml`), and automated assistant workflows.
- **`.github/agents/pr-reviewer.agent.md`**: PR review protocol for Rust changes.
