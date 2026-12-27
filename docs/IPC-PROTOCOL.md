# IPC protocol v1 (draft)
Transport: Unix domain socket on macOS/Linux; named pipes future. Rust owns listener. Blood policy worker may use framed stdio. Frame: 4-byte unsigned big-endian length followed by UTF-8 JSON, max 1 MiB. Reject malformed frames before dispatch.
```json
{"version":1,"request_id":"uuid","method":"session.submit","params":{"workspace":"/path/project","artifact":"apk","priority":"normal"}}
```
Response contains version, request_id and either result or error. Events contain session_id, sequence, type and sanitized payload. Methods: hello, session.submit/list/status/pause/resume/cancel, governor.snapshot, report.get, events.subscribe. Internal policy proposal includes snapshot generation and candidate ID; no arbitrary executable from public clients.
Handshake checks version and capabilities. Idempotency keyed by peer and request ID; bounded event buffers; reconnect using last sequence or full snapshot. Slow clients cannot block scheduling. Timeouts and limits configurable; test partial frames, reconnect, duplicate requests, invalid peer and version mismatch.
