# hope-top — OpenTUI terminal dashboard

`hope-top` is the optional `hope top` dashboard, built with
[OpenTUI](https://opentui.com/) 0.9.19 (Rust binding) and the local Hope
coordinator Unix-socket IPC. It uses real coordinator data only; there is no
simulation mode, mock subsystem, or fabricated benchmark/metric value.

## Build and run

The native OpenTUI 0.9.19 library is fetched from the pinned
`anomalyco/opentui` release, SHA-256 verified, and extracted to git-ignored
`vendor/opentui-native`:

```sh
./scripts/fetch-opentui.sh
cargo build --manifest-path core/rust/Cargo.toml -p hope-top
core/rust/target/debug/hope-top --home "$HOPE_HOME"
```

Cargo finds the library through `.cargo/config.toml` (`OPENTUI_LIB_DIR`
relative to the workspace root). Supported native targets: macOS arm64 and
Linux x86_64. Other hosts fail in `fetch-opentui.sh` with an explicit message.
For a non-interactive snapshot or script, use `--once` or pipe stdin; that path
emits plain text with no ANSI control codes.

## Design tokens

The visual language follows the supplied Hope TUI design bundle:

| Token | Dark | Light | Role |
|---|---|---|---|
| `bg` | `#0c0e10` | `#f4f5f7` | viewport |
| `panel` | `#111418` | `#ffffff` | panels |
| `up` | `#171b20` | `#e9edf1` | tab bar / table header |
| `line` | `#292f36` | `#d3d9df` | dividers |
| `active` | `#52606d` | `#8995a3` | panel outline / scrollbars |
| `fg` | `#e6edf3` | `#18212b` | primary text |
| `sub` | `#9ba7b4` | `#52606d` | secondary text |
| `dim` | `#687582` | `#788592` | muted detail |
| `a` | `#34d399` | `#047857` | selection / focus / accent |
| `ok` | `#22c55e` | `#15803d` | success |
| `warn` | `#eab308` | `#a16207` | warning |
| `err` | `#ef4444` | `#b91c1c` | failure |
| `blue` | `#60a5fa` | `#1d4ed8` | information |
| `violet` | `#a78bfa` | `#7c3aed` | paused / experimental |
| `sel` | `#1c2d27` | `#dcefe6` | selected row |

Spacing uses 2/4/8/12-cell rhythm with square 1-cell borders. The terminal
font is the user's choice; a JetBrains Mono-first terminal matches the supplied
design. `t` toggles dark/light; `NO_COLOR`, `--no-color`, or `TERM=dumb` use a
monochrome fallback where text labels and inverse selection carry state.

## Navigation and controls

| Keys | Action |
|---|---|
| `1`–`8`, `Tab`, `Shift+Tab` | Overview, Sessions, Scheduler, Resources, Cache, Logs, Benchmark, Settings |
| Up/Down or `j`/`k` | Select a session or scroll the focused scroll panel |
| `Enter` | Inspect the selected session (switches to Sessions) |
| `c`, then `y`/`n` or Esc | Confirm/cancel `session.cancel` |
| `p` / `s` | Pause a queued session / resume a paused session |
| `x`, then `y`/`n` or Esc | On Cache: confirm/cancel `cache.clear` (unleased entries only) |
| `r` | Refresh now |
| `t` | Toggle light/dark when color is enabled |
| `q` or Ctrl+C | Quit |

No key sends a destructive action without confirmation. The cancellation path
waits for the coordinator RPC result before reporting `cancel requested`, so
quitting immediately after the message cannot race the request. The TUI is
read-only except for the explicit pause/resume/cancel/cache-clear actions.

## Panels and honest data

- **Overview**: CPU load/cores, pressure/admission, memory physical usage,
  build budget, reserve, disk, cache flag, policy engine; sessions table;
  selected-session inspector with queue reason; live event + build-log tail.
- **Sessions**: all sessions with framework/target/priority/state/reserved/
  observed/elapsed and the full inspector.
- **Scheduler**: governor pressure/admission/budget/reservations and ordered
  session queue with queue reasons.
- **Resources**: telemetry fields and explicit `N/A` for missing probes;
  unknown fields and capability notes come from the coordinator.
- **Cache**: `cache.stats` and safe `cache.clear`; never claims the cache
  bypasses Gradle.
- **Logs**: bounded sanitized events plus selected session raw build-log
  lines; raw log timestamps are unknown and render as `--:--:--`.
- **Benchmark**: no live benchmark IPC exists; states that explicitly and
  shows the reproducible H02/H13 command and proposed gates instead of fake
  numbers.
- **Settings**: runtime governor policy, coordinator/version/pid/uptime, cache
  flag, cancel grace/kill wait, and CLI equivalents.

At widths below 100 columns the Overview collapses to Summary + Sessions +
Inspector and the tab bar shows the active tab plus the next two. Panels with
long content are scrollable. Unknown or failed probe values always render
`N/A`, never `0`.

## Verification

- `cargo test -p hope-top` covers tokens, confirmation prompts, inspector
  unknown handling, plain snapshot contract, and headless OpenTUI renders at
  100x30 and 60x24 across all eight tabs.
- `tests/e2e_top.sh` covers `--once`, non-TTY output, invalid args exit 2,
  connect failure exit 3, PTY navigation, queue reason, cancel confirmation,
  narrow terminal, and coordinator health after exit.
