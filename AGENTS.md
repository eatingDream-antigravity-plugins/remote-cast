# AGENTS.md

Guidance for AI coding agents working in `chrome-stream-mcp` (runtime MCP workflows: [skills/chrome-stream/SKILL.md](skills/chrome-stream/SKILL.md); humans: [README.md](README.md)).

## Build, Test & Security Gates (run before every PR)

```sh
npm --prefix panel run typecheck && npm --prefix panel run build && npm --prefix panel test
cargo fmt --check && cargo clippy --locked --all-targets -- -D warnings && cargo test --locked
./scripts/check_sanitized.sh
```

Release binary build (remap local paths):

```sh
RUSTFLAGS="--remap-path-prefix=$HOME=/build" cargo build --release --locked
```

## Invariants

- Enforce loopback-only (`127.0.0.1` / `::1`) targets and `0600` local relay socket permissions; never make outbound network requests.
- Keep `panel/dist/panel.html` within the `10 MiB` SEP-1865 limit and keep zero always-on `rules/AGENTS.md` in the plugin bundle.
- Redact local paths and raw DevTools WebSocket tokens from all tool outputs; never auto-dial Chrome on `chrome_stream_stage` and never auto-create `about:blank` when all tabs are closed.
- Never commit personal paths, tokens, or emails (`./scripts/check_sanitized.sh` must exit 0).
