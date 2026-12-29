# Changelog

All notable changes to this project are documented here.
The project uses [Semantic Versioning](https://semver.org/) and updates this file automatically via [Release Please](https://github.com/googleapis/release-please) from Conventional Commits.

## [0.9.6](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.9.5...v0.9.6) (2026-12-29)


### Bug Fixes

* **doctor:** report DevToolsActivePort permission denial and refresh dependencies ([#96](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/96)) ([39982d0](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/39982d03c81f5c8f1480f889125a2d30f2456fd0))

## [0.9.5](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.9.4...v0.9.5) (2026-12-04)


### Documentation

* prune restated architecture map from AGENTS.md ([#85](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/85)) ([98d2914](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/98d2914a85d53441187bb6dc3da9d4215ae17f21))

## [0.9.4](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.9.3...v0.9.4) (2026-12-04)


### Bug Fixes

* **tests:** eliminate 45ms piggyback timing race in cdp_client test ([#83](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/83)) ([9282b34](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/9282b34740b2b17ba80370439c48c5dd785b62df))

## [0.9.3](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.9.2...v0.9.3) (2026-12-04)


### Bug Fixes

* **tests:** eliminate CI timing races in invariant tests ([#81](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/81)) ([1cee12f](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/1cee12fd1277b144aabe846940eca56b6d7d248a))

## [0.9.2](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.9.1...v0.9.2) (2026-12-03)


### Code Refactoring

* zero-copy screencast pipeline, modular relay/panel, and invariant suite ([#79](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/79)) ([fb33e74](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/fb33e743c4b968ad1135f3e2e9ffd224d40ea512))

## [0.9.1](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.9.0...v0.9.1) (2026-12-03)


### Bug Fixes

* **panel:** sync Panel Kit v0.5.1 (fa2377ac7ab4) ([#77](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/77)) ([67fbc53](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/67fbc53ff55aad1db30076b464ea014f30fae28d))

## [0.9.0](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.8.2...v0.9.0) (2026-12-01)


### Features

* **relay:** add SCM_RIGHTS FD transfer and export/adopt session handoff RPCs ([#75](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/75)) ([3c828a3](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/3c828a3e87eb713c1114acf985468c40f242946b))
* **relay:** live-handoff active Chrome sessions across relay version upgrades ([#76](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/76)) ([32e5d91](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/32e5d91e5dcac3c63bfb58658fa199bab4972535))


### Bug Fixes

* **connect:** allow instant cancellation during Chrome auth and preserve shared relay socket ([#73](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/73)) ([890a19c](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/890a19cb6f0c627923883347b8ef1e00c11550c0))

## [0.8.2](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.8.1...v0.8.2) (2026-12-01)


### Bug Fixes

* **stream:** eliminate Remote Control WAN latency spikes and piggyback input frames ([#71](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/71)) ([2434762](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/2434762d70fa4dfc1e32a04715d3d2c1195b6fbe))

## [0.8.1](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.8.0...v0.8.1) (2026-11-30)


### Bug Fixes

* **release:** package README.zh-CN.md and drop dead rules check in install.sh ([#68](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/68)) ([6abfb5d](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/6abfb5d3dc5d427179e2e1581092680c34549b17))

## [0.8.0](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.10...v0.8.0) (2026-11-30)


### Features

* **panel:** extract shared mountChromeView for Agy Deck embedding ([#66](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/66)) ([e56d009](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/e56d009a46c2eb97ff8e5905607b20ecabe689ec))

## [0.7.10](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.9...v0.7.10) (2026-11-30)


### Bug Fixes

* remove non-essential checksum verification, sync kit v0.4.8, and prune stale docs ([#63](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/63)) ([3c505f3](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/3c505f34c6a2b0d3fbc08614237ce7668f2551f6))

## [0.7.9](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.8...v0.7.9) (2026-11-30)


### Bug Fixes

* **kit:** sync agy-mcp-kit v0.4.7 inline auto-resize ([#61](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/61)) ([ccc4f35](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/ccc4f35990d1608b698042afbe312f3d5ab9dc33))

## [0.7.8](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.7...v0.7.8) (2026-11-30)


### Bug Fixes

* **settings:** clear settingsError when original file is restored after symlink error ([#59](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/59)) ([ff941c3](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/ff941c3666cc963d99ed642bdbeb34dc1beac7d3))

## [0.7.7](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.6...v0.7.7) (2026-11-30)


### Bug Fixes

* harden URL/settings privacy, portable awk installer, and 256-event batching ([#57](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/57)) ([8c2afed](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/8c2afed5317e7e51fe42b7bb2fead291e022ee9e))

## [0.7.6](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.5...v0.7.6) (2026-11-29)


### Bug Fixes

* **panel:** Clean-Slate responsive Remote Cast UI and panel-kit sync ([#54](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/54)) ([20edfb9](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/20edfb9c7edf29cb2418d2dcb71dbd4d0e22dd7f))

## [0.7.5](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.4...v0.7.5) (2026-11-29)


### Bug Fixes

* **panel:** align responsive container widths, 0px header jump, and panel-kit v0.4.4 ([#52](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/52)) ([40c4bb8](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/40c4bb8ac75b2542a1fa23202b0d6d623781757b))

## [0.7.4](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.3...v0.7.4) (2026-11-28)


### Bug Fixes

* **panel:** adopt Panel Kit v0.4.2 theme and high-density compact layout ([446e5b6](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/446e5b6828edb785ea4eb62608b7f357f958724b))

## [0.7.3](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.2...v0.7.3) (2026-11-28)


### Bug Fixes

* eliminate Frame-0 white flash, keep idle SWR fresh, and polish EN/ZH copy ([#47](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/47)) ([c8dc91d](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/c8dc91dac8695c10bc08ecd88788311c48d73461))

## [0.7.2](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.1...v0.7.2) (2026-11-28)


### Bug Fixes

* **panel:** enforce single-flight priority RPC serializer and localize busy errors ([#45](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/45)) ([defe210](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/defe2109ed7b45cb42fa6eb1ecd82e19c4845bf6))

## [0.7.1](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.7.0...v0.7.1) (2026-11-28)


### Performance Improvements

* add bootTs, 0ms localStorage SWR hydration, poll coalescing, and if_hash ([#42](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/42)) ([d3e3168](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/d3e31684c5350aa1e8673bd125c607c307113f53))

## [0.7.0](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.6.2...v0.7.0) (2026-11-28)


### Features

* default disconnect to grant-preserving standby with explicit revoke ([#40](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/40)) ([6186400](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/618640037cdbdc06fa38dad049eeec47ed2416ce))

## [0.6.2](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.6.1...v0.6.2) (2026-11-28)


### Bug Fixes

* harden panel XSS, installer, discovery, settings, and relay IPC ([#38](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/38)) ([4a95bec](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/4a95becd5b555ac38f47fc187836e8d385753111))

## [0.6.1](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.6.0...v0.6.1) (2026-11-27)


### Bug Fixes

* recycle stale idle relay daemons and fix standby error banner UI ([#36](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/36)) ([cb3ffc3](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/cb3ffc32ee022f74dcb2dac21eb9972e73a199cf))

## [0.6.0](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.5.5...v0.6.0) (2026-11-27)


### Features

* Lucid Indigo 64 KiB TS panel, non-focus-stealing tabs, settings hot-reload, and Pause/Disconnect UX ([#33](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/33)) ([c5a1d52](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/c5a1d5202b10ab91ecb76252d8d1cba30398b436))

## [0.5.5](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.5.4...v0.5.5) (2026-11-27)


### Bug Fixes

* use dedicated auto-selected debug port for Remote Chrome ([#31](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/31)) ([707d2ff](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/707d2ff3c0a5754f44a25dca3897c511a02678b0))

## [0.5.4](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.5.3...v0.5.4) (2026-11-27)


### Bug Fixes

* unify Remote Cast titles, kebab-case URLs, iframe height, and outcome-first docs ([#29](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/29)) ([15ebf9b](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/15ebf9ba8c675a67f05c97e13d410e4c43998fc5))

## [0.5.3](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.5.2...v0.5.3) (2026-11-27)


### Bug Fixes

* shorten app-only launch tool to chrome_stream_launch (&lt;=64 chars) ([#27](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/27)) ([c5800c1](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/c5800c1857d468bd3f39247059eace0724c2c969))

## [0.5.2](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.5.1...v0.5.2) (2026-11-27)


### Bug Fixes

* tighten chrome-stream skill trigger guard and Remote Cast branding ([#25](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/25)) ([095a2d8](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/095a2d852b6fb4f4ae177c06b422976f26139fe1))

## [0.5.1](https://github.com/eatingDream-antigravity-plugins/remote-cast/compare/v0.5.0...v0.5.1) (2026-11-26)


### Bug Fixes

* align display branding and panel wordmark to Remote Cast ([#22](https://github.com/eatingDream-antigravity-plugins/remote-cast/issues/22)) ([793e3de](https://github.com/eatingDream-antigravity-plugins/remote-cast/commit/793e3de61e2d4b999f78f37ee013e6891b7e4b10))

## [0.5.0](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.4.0...v0.5.0) (2026-11-26)


### Features

* Standby/Wake zero-re-Allow, isolated Remote Chrome launcher, weak-net crisp WebP settle, and Editorial-Warm panel ([#20](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/20)) ([ab7e23b](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/ab7e23bf659c2034c8f6aa7a3405e1d0da4278d8))

## [0.4.0](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.3.3...v0.4.0) (2026-11-26)


### Features

* **ai:** add llms.txt, root AGENTS.md, and cross-client AI integration docs ([#18](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/18)) ([e9421c7](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/e9421c743885d33ac658b4343e8110be33790be6))

## [0.3.3](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.3.2...v0.3.3) (2026-11-26)


### Bug Fixes

* **arch:** decouple CDP subsystems, fix SWR downgrade and RTT skew, reclaim bundle headroom ([#16](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/16)) ([4194bc5](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/4194bc5393511fe9da62f4a4a0554c951d11c914))

## [0.3.2](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.3.1...v0.3.2) (2026-11-25)


### Bug Fixes

* **panel:** lock stage viewport aspect ratio to eliminate quality-switch zoom jitter ([#14](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/14)) ([df713e3](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/df713e3beea1d1e444996709671a40cdf2a7a266))

## [0.3.1](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.3.0...v0.3.1) (2026-11-24)


### Code Refactoring

* trim redundant tests and tighten documentation ([#12](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/12)) ([44b304c](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/44b304cdf94655d252d2df46377957790416f54b))

## [0.3.0](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.2.0...v0.3.0) (2026-11-24)


### Features

* **panel:** add adaptive background refresh and instant pane reveal wake ([#11](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/11)) ([1d05ea7](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/1d05ea75d79d0564c1acecc870e3ba7859cced7b))


### Bug Fixes

* **docs:** serve release badge from first-party assets/release-badge.svg ([#10](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/10)) ([68dcdfd](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/68dcdfd79f529f1f2a856bf24d0c0f8591a53ef8))
* **docs:** use shields static/v1 query URL so release-please preserves badge color ([#9](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/9)) ([2ecced1](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/2ecced1c7e6d1da1c1e10686275275a1e2c7a806))


### Documentation

* replace dynamic release badge with auto-bumped static badge ([#7](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/7)) ([e043383](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/e043383931e813628bf635d3d0033a018f9cd7bf))

## [0.2.0](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/compare/v0.1.0...v0.2.0) (2026-11-24)


### Features

* complete interactive controls, idle/dialog/disconnect fixes, discovery, bilingual UI, and safety docs ([#6](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/6)) ([e49290a](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/e49290ab5a94a4ffabe9f709c458cc0edf4bfb70))


### Documentation

* **readme:** rewrite bilingual READMEs for human readability and usage focus ([#3](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/issues/3)) ([7448dfc](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/commit/7448dfc72e35c5555b4dac94863026aa2ed0e69c))

## [0.1.0](https://github.com/eatingDream-antigravity-plugins/chrome-stream-mcp/releases/tag/v0.1.0) - 2026-11-24

Initial open-source release.

### Features
- **Native Rust Single Binary (`chrome-stream-mcp`)**: Pure-Rust loopback RFC 6455 WebSocket CDP client with SSRF guards, FIPS 180-4 SHA-1 frame hashing, detached `0600` Unix-socket relay daemon (`relay`), concurrent MCP stdio server (`serve`), and diagnostics CLI (`doctor --json`).
- **Persistent Single-Approval CDP Relay**: Keeps Chrome's authorized remote-debugging WebSocket alive across MCP server restarts and auto-stops GPU screencasting after 12 seconds of inactivity.
- **Resilient Zero-Tab & Explicit Connection Lifecycle**: Respects zero open Chrome tabs without forcing `about:blank`, avoids auto-dialing Chrome on stage open, and provides always-visible **Connect**, **Pause/Resume**, and **Disconnect** controls.
- **Weak-Network Streaming Engine**: 4-tier adaptive screencast quality (`ultra`, `low`, `medium`, `high`) driven by RTT telemetry, SHA-1 frame deduplication (`unchanged: true`, zero redundant bytes), `tabsHash` elision, and coalesced non-blocking input dispatch.
- **Zero-Flash Dark-First SEP-1865 Panel (`panel/dist/panel.html`, < 42 KiB)**: Self-contained `default-src 'none'` UI with transparent-background host CSS variable guards, double-buffered `createImageBitmap` rendering, and zero external URLs.
- **On-Demand Agent Skill (`skills/chrome-stream/SKILL.md`)**: Minimal-intrusion Antigravity plugin packaging with zero `rules/AGENTS.md` and automated cross-platform GitHub Release binaries + `scripts/install.sh`.
