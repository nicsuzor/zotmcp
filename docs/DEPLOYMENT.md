# ZotMCP Container Deployment

`deploy/Dockerfile` builds a minimal non-root distroless container image (`< 50 MB`, `USER 65532:65532`) containing only `/usr/local/bin/zotmcp`.

## Automated GHCR Publishing

`.github/workflows/build.yml` builds and verifies the image on pull requests and `main` pushes, and publishes `ghcr.io/nicsuzor/zotmcp` on pushes to `main`, `v*` tags, or manual `workflow_dispatch`:

- **Published tags**: `:latest`, `:v<version>`, `:sha-<7char>`, and `:<full-sha>` (plus `:<tag>` on `v*` tag pushes if different from `:v<version>`).
- **OCI metadata**: Sets `org.opencontainers.image.source` to link the package to this repository.
- **Image invariants enforced in CI**: Image size `< 50 MB` (`52,428,800` bytes) and container user `65532:65532`.

## Running the Container

### Important Bind & Volume Details

1. **HTTP bind address**: `src/cli.rs` defaults `--bind` to `127.0.0.1:8080`, while `deploy/Dockerfile` exposes port `8024` and defaults `CMD` to `["serve", "--transport", "http"]`. When running in Docker and publishing or proxying port `8024`, pass explicit `serve --transport http --bind 0.0.0.0:8024`.
2. **Non-root `/data` ownership**: Because the runtime image runs as `65532:65532`, ensure any mounted `/data` volume or host directory is writable by UID/GID `65532` (for example via a one-shot init step `chown -R 65532:65532 /data`).

### Quick `docker run`

```bash
docker run --rm -p 8024:8024 \
  -v zotmcp-data:/data \
  -e ZOTMCP_DB_PATH=/data/zotmcp.db \
  -e ZOTERO_API_KEY="<zotero-api-key>" \
  -e ZOTERO_LIBRARY_ID="<library-id>" \
  -e ZOTERO_LIBRARY_TYPE=group \
  ghcr.io/nicsuzor/zotmcp:latest \
  serve --transport http --bind 0.0.0.0:8024
```

### Example `docker-compose.yml`

```yaml
services:
  zotmcp-init:
    image: busybox:1.36
    command: ["chown", "-R", "65532:65532", "/data"]
    volumes:
      - zotmcp-data:/data
    restart: "no"

  zotmcp:
    image: ghcr.io/nicsuzor/zotmcp:latest
    depends_on:
      zotmcp-init:
        condition: service_completed_successfully
    user: "65532:65532"
    command: ["serve", "--transport", "http", "--bind", "0.0.0.0:8024"]
    ports:
      - "127.0.0.1:8024:8024"
    volumes:
      - zotmcp-data:/data
    mem_limit: 1024m
    environment:
      ZOTMCP_DB_PATH: /data/zotmcp.db
      ZOTERO_API_KEY: ${ZOTERO_API_KEY}
      ZOTERO_LIBRARY_ID: ${ZOTERO_LIBRARY_ID}
      ZOTERO_LIBRARY_TYPE: ${ZOTERO_LIBRARY_TYPE:-group}
      # Optional capabilities:
      # EMBEDDER_PROVIDER: gemini
      # EMBEDDER_API_KEY: ${EMBEDDER_API_KEY}
      # MISTRAL_API_KEY: ${MISTRAL_API_KEY}
      # OPENALEX_API_KEY: ${OPENALEX_API_KEY}
      # UNPAYWALL_EMAIL: ${UNPAYWALL_EMAIL}
      # OTEL_EXPORTER_OTLP_ENDPOINT: ${OTEL_EXPORTER_OTLP_ENDPOINT}

volumes:
  zotmcp-data:
```

## Security & Network Boundary

- ZotMCP's HTTP transport (`POST /mcp`, `GET /health`, `GET /healthz`) has no built-in authentication. Bind to `127.0.0.1` or place it behind an authenticated reverse proxy / private network.
- `ZOTMCP_SYNC_WRITEBACK_FULLTEXT` defaults to `false` so background sync and `read_fulltext` stay `GET`-only against Zotero.
- `ZOTMCP_ALLOW_DELETE` defaults to `false`.
