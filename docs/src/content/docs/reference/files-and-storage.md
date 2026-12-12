---
title: Files and storage
description: Canonical claude-code-proxy configuration, credential, device ID, log, error, traffic-capture, and service-log paths on macOS, Linux, and Windows.
---

claude-code-proxy separates configuration and credentials from runtime state.

## Directory roots

| Platform | Configuration root | State root |
| --- | --- | --- |
| macOS | `~/.config/claude-code-proxy` | `${XDG_STATE_HOME:-~/.local/state}/claude-code-proxy` |
| Linux | `${XDG_CONFIG_HOME:-~/.config}/claude-code-proxy` | `${XDG_STATE_HOME:-~/.local/state}/claude-code-proxy` |
| Windows | `%APPDATA%/claude-code-proxy` | `%LOCALAPPDATA%/claude-code-proxy` |

Windows falls back to `%USERPROFILE%/AppData/Roaming` and `%USERPROFILE%/AppData/Local` when the corresponding environment variable is absent.

`CCP_CONFIG_DIR` replaces the configuration root for the current process. It does not change the state root.

## Configuration

`config.json` lives directly under the configuration root. See [Configuration](/reference/configuration/) for its schema and precedence.

## Provider credentials

Codex uses the file created by `codex login`. The proxy looks up `CCP_CODEX_AUTH_FILE` first, then `$CODEX_HOME/auth.json`, then `~/.codex/auth.json`. The proxy reads one file and writes refreshed tokens back to that file. `CCP_CONFIG_DIR` leaves this location unchanged.

For named Codex logins, `<configuration-root>/codex/accounts.json` stores names, registration IDs, login identity hashes, priorities, dates and linked home paths. It contains no OAuth tokens. A new sign-in managed by the proxy lives in `<configuration-root>/codex/accounts/<id>/auth.json`. Linked homes keep their existing files and are preserved when unregistered.

`<state-root>/codex/accounts/<id>.json` stores observed weekly usage, reset and retry times, and authentication failures. An operating-system lock protects the selected login and any login still serving a request. The WebSocket history used to continue a conversation across logins stays in memory for that CLI connection. See [Codex accounts](/reference/command-reference/#codex-accounts) for available commands.

Cursor uses the `claude-code-proxy.cursor` Keychain service on macOS.

Kimi and Grok use `<configuration-root>/<provider>/auth.json` on every platform. Cursor uses the same file layout on Linux and Windows. File-backed credentials are written with restrictive permissions where supported.

When `CCP_CONFIG_DIR` is set, proxy-owned file credentials use
`<CCP_CONFIG_DIR>/<provider>/auth.json`, including Cursor on macOS.
`CCP_CURSOR_AUTH_TOKEN` bypasses Cursor's local credential store for that
process.

OpenCode Go is the exception: it reads its API key from
`CCP_OPENCODE_API_KEY`, `OPENCODE_API_KEY`, or `opencode.apiKey` in
`config.json` and does not create a provider auth store.

Registered Claude accounts use `<configuration-root>/anthropic/accounts.json`
on every platform, with mode `0600` on Unix. The file stores account names,
tokens, registration timestamps, and per-account integer priorities (0–100).
Older registrations without `priority` use 0. The proxy loads registrations at
startup and picks up priority edits before the next Claude request. Tokens
come from this file independently of Claude Code's Keychain credentials.
Account selection, temporary blocks,
and invalidation state are kept in memory and reset when the proxy restarts.

The proxy manages Grok and Cursor credentials independently of their native clients.

## Claude account usage snapshots

`<state-root>/anthropic/accounts/<account>.json` stores usage separately from
`proxy.log`, one file per loaded account. For example, the default macOS path
for `first` is `~/.local/state/claude-code-proxy/anthropic/accounts/first.json`.
These files contain no tokens and use mode `0600` on Unix.

At server startup, the proxy initializes files for every loaded account and sends
one small `claude-fable-5-1` request per account (`max_tokens: 1`, no streaming).
Fable responses can report both weekly windows (`7d` and `7d_oi`).
Up to three probes run concurrently, each with a ten-second timeout. The proxy
finishes these checks before accepting client requests. They consume a small
amount of allowance and can start an unused five-hour window.

Each probe updates its account's JSON and the running pool's eligibility using
the normal 98% threshold, 429 block, and 401 invalidation rules. Checks do not
advance the preferred account or generate account-selection events. A failed
check does not prevent checks of the remaining accounts or server startup.
Missing window headers remain `null`; an HTTP failure is recorded in
`lastResponseStatus`, while a connection failure leaves it `null`.

`anthropic_accounts_refresh_started` and `anthropic_accounts_refresh_completed`
mark the startup checks in `proxy.log`. Each account produces
`anthropic_account_usage_refreshed` or `anthropic_account_usage_refresh_failed`;
the actual window values and reset times are stored in the individual JSON files.
The completion event includes pool counts and `failedAccountCount`.
An HTTP error, a connection error, or a response without any watched window
headers counts as a failed refresh; unavailable windows are never reported as zero.

During normal traffic, the first account selection and each account switch
refresh all loaded accounts' snapshots, and each upstream response updates the
responding account. Previously observed windows are retained within the process.
Disk writes run on a dedicated worker without delaying upstream responses or
holding the account pool lock. Pending updates for the same account are combined
into its newest snapshot, so JSON files can briefly lag behind the running pool.
The worker preserves observation order and bounds queued snapshots by the number
of loaded accounts. Startup waits for its queued writes before accepting requests,
and normal shutdown drains pending writes.
Runtime snapshots use atomic replacement with OS-managed disk writeback, avoiding
a forced disk synchronization for every observation. Their contents are recreated
from the startup probes.
Commands such as `models` or `kimi auth status` do not query accounts or create
or overwrite snapshots. Files are replaced atomically; a write failure produces
`anthropic_account_usage_write_failed` without failing requests or startup.
Successful startup probes replace old window observations. Failed or empty probes
retain previously saved windows so an omitted exhausted limit is not lost.

`anthropic accounts update` explicitly probes all registered accounts and saves
the refreshed snapshots before returning. It preserves the last selection.
When a successful probe returns usage headers, its reported window set replaces the old
snapshot. An omitted weekly window has a `null` value and does not affect availability. Connection failures,
server errors, and responses without usage headers preserve the previous usage;
401 and 429 responses can still update invalidation or block status. Storage
failures and partial refresh failures cause a nonzero exit.

Explicit updates are also published atomically to
`<state-root>/anthropic/accounts/.refresh/accounts/<account>.json`, separately from the
background snapshot writer. A running proxy imports newer observations once per
second even without client traffic, and again before every upstream attempt,
including account failover after a 429. The local watcher makes no upstream
requests and stops with the service. Fresh allowance recomputes eligibility and
releases cached blocks without a restart. Unchanged update files
are not parsed again. The pool lock is not held during file I/O, and a failed
import leaves the current pool intact. The `anthropic_accounts_usage_reloaded`
event records imported updates. Restarting is not required for usage updates;
registration changes still require a restart.

Explicit updates are retained independently for each account, including when a
later update fails for that account. Publishers serialize writes and merge each
window by its own microsecond revision. A newer 7d-only response does not discard
a pending Fable observation, and confirmed absent windows cannot be resurrected
by older updates. Authentication and 429 retry deadlines have separate ordering
from quota windows. Failed startup probes preserve an unexpired saved retry
deadline even when no quota headers were available. Partial 429 responses retain
unobserved windows; failed or empty probes do not release known limits.

| Field | Meaning |
| --- | --- |
| `account` | Registered name. |
| `active` | Whether this was the last account selected for a normal request when the snapshot was written. Startup probes do not select an account. |
| `selectionCursor` | Starting account for circular tie-breaking. Before the first request it reflects the server's startup preference. |
| `asOf` / `asOfUnixSecs` | Snapshot time, as UTC RFC 3339 / Unix seconds. |
| `lastResponseAt` / `lastResponseStatus` | Last upstream response observed for this account, or `null`. |
| `lastResponseAtUnixMicros` | Ordering timestamp for response observations, used when importing explicit usage refreshes. |
| `windowUpdatedAtUnixMicros` | Per-window revisions, including confirmed absence, used to merge quota observations. |
| `blockStatusAtUnixMicros` | Ordering timestamp for authentication and retry status. |
| `retryAfterUntilUnixSecs` | Saved 429 retry deadline, independent of usage-window resets. |
| `switchThreshold` | Usage threshold used by the running proxy, normally `0.98`. |
| `eligible` | Whether the local pool permits selection at `asOf`; this is not confirmation of remaining upstream allowance. |
| `invalid` | Whether a 401 has invalidated the account in this process. |
| `blockedUntil` / `blockedUntilUnixSecs` | Latest local block expiry, or `null`. Several windows or a 429 can extend this beyond any individual window reset. |
| `windows` | Keys `7d` and `7d_oi`, each containing its latest observation or `null` when unknown. |

Each known window contains `utilization` (a fraction, so `0.98` means 98%),
`observedAt` / `observedAtUnixSecs`, `resetAt` / `resetAtUnixSecs`, and `state`.
Reset times can be `null` if the upstream omitted them. Missing window headers
in normal traffic preserve the previous observation and its original time.
Explicit usage refreshes replace the window set as described above. A response
without any usage headers does not establish that an account has no limit.

`state` is `below_threshold`, `threshold_reached`, or `reset_elapsed`, evaluated
at the snapshot's `asOf`. `reset_elapsed` means the advertised reset time has
passed; the previous utilization remains visible until a new response confirms
usage in the next window. After queued writes finish, files do not update while
the proxy is idle, so compare reset and block times with the current time when
reading an older snapshot.

Lowercase letters, digits, `-`, and `_` are used directly in filenames. Other
bytes, including uppercase letters, are percent-encoded to avoid path traversal
and collisions on case-insensitive filesystems. Very long or reserved names use
a hash filename; the `account` field retains the original name. Files for removed
accounts may remain as old snapshots; use `anthropic accounts list` to identify
current registrations.

Selection logs include `registeredAccountCount`, `loadedAccountCount`, and
`registrationReloadRequired`, distinguishing registrations added on disk from
the running pool. Registration count and reload status are `null` if the file
cannot be read. Selection, block, and invalidation logs also include
`eligibleAccountCount`, `blockedAccountCount`, `invalidAccountCount`, and
`allAccountsUnavailable`. These counts describe the loaded pool; unknown usage
does not by itself make an account unavailable.

## Kimi device ID

Kimi stores a persistent UUID at `<configuration-root>/kimi/device_id` for file-backed setups. It is bound into the Kimi token and must remain paired with that login.

## Structured log

`proxy.log` lives under the state root. It uses JSON Lines and rotates at 20 MiB. Known credential keys, including authorization, access tokens, refresh tokens, ID tokens, and account headers, are redacted before writing.

Anthropic transport failures that produce a proxy 502 also emit
`anthropic_upstream_request_failed` at warning level. The event contains:

- `reqId`, `account`, and `ms`: the request, selected account, and elapsed time for
  the failed attempt. `account` is `null` when using incoming credentials or when
  building the request fails before account selection.
- `errorChain` and `rootCause`: the error and its nested causes, including the
  underlying DNS, TLS, connection, or protocol error when available.
- `phase`: `build`, `connect` (including DNS and TLS), or `send` (the overall
  request through response headers when the client cannot identify a more
  specific phase). `isConnect` and `isTimeout` provide the HTTP client's
  classifications without guessing from error text.
- `ioKind` and `osError`: the I/O error kind and OS error code, when available.
- `upstream`: the upstream origin, without URL credentials, path, query, or
  fragment. Request headers and bodies are not included in this event.

Startup transport failures include the same error details in
`anthropic_account_usage_refresh_failed`. These events are written with the
normal logging settings; traffic capture and verbose logging are not required.
Use `reqId` to correlate a relay failure with `request_completed` and
`request_failed` in the same file.

A Homebrew service also writes `service.log` under the state root.

## Failed responses

`errors/` under the state root contains JSON files for failed proxy responses. A `request_failed` log event includes `errorFile`, which points to the complete redacted payload.

Error payloads are safer to share than raw traffic captures, but inspect their prompt-derived content and paths before publishing them.

## Traffic captures

Set `CCP_TRAFFIC_LOG=1` to create captures under `traffic/` in the state root. Requests are grouped by Claude Code session and request sequence. A request directory can include:

- inbound Anthropic request and metadata
- translated upstream request
- upstream URL and redacted headers
- raw or decoded upstream events
- translated downstream events and response
- transport or reducer error details

Event filenames use monotonic sequence numbers so lexical order preserves emission order.

<div class="security-callout">
<strong>Traffic captures preserve content.</strong> Header and token redaction does not remove prompts, source code, tool definitions, tool inputs, tool results, images, or provider output. Treat the entire directory as sensitive user data.
</div>

Enable capture only for a focused reproduction, keep the directory local, and delete it after the investigation.
