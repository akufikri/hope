# CLI contract
```sh
hope doctor
hope build --apk --mode balanced --priority high
hope build --aab --variant release
hope sessions list
hope sessions pause SESSION_ID
hope sessions resume SESSION_ID
hope sessions cancel SESSION_ID
hope top
hope report SESSION_ID --format json
hope governor set --max-memory 4GiB
hope benchmark --baseline optimized-gradle
```
Commands are proposed, not implemented. Default foreground build waits and propagates build failure; Ctrl-C requests cancellation of its own session. Pause stops admission only. Machine-readable output goes to stdout, diagnostics to stderr. Exit codes: 0 success, 2 usage, 3 environment, 4 build failure, 5 verification, 6 cancellation, 7 coordinator failure. Eco/Balanced/Turbo are policy presets; all preserve safety reserve. Global policy changes require explicit user action and cannot revoke active reservations.
