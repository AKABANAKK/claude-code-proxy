---
title: Command reference
description: Canonical claude-code-proxy command syntax for serving, monitoring, listing models, version output, and provider authentication.
---

Running `claude-code-proxy` without a subcommand is equivalent to `claude-code-proxy serve`.

## Global version commands

```sh
claude-code-proxy --version
claude-code-proxy -v
claude-code-proxy version
```

Each prints `claude-code-proxy <version>`.

## `serve`

```sh
claude-code-proxy serve [--port <PORT>] [--no-monitor]
```

Starts the local HTTP proxy and blocks until shutdown.

| Option | Behavior |
| --- | --- |
| `--port <PORT>` | Overrides `PORT`, `config.json`, and the default for this invocation. |
| `--no-monitor` | Uses plain output even when stdout is a terminal. |

The bind address comes from `CCP_BIND_ADDRESS` or `bindAddress`. Interactive stdout opens the monitor unless `--no-monitor` is present. Non-terminal stdout uses plain mode.

Plain mode continues collecting monitor history and supports separate dashboards. SIGTERM (Unix) and Ctrl-C request graceful service shutdown.

## `codex serve` and `codex profile`

```sh
claude-code-proxy codex serve [--port <PORT>] [--no-monitor]
claude-code-proxy codex profile [--port <PORT>]
```

`codex serve` starts a loopback listener for registered logins or the current Codex login. It initializes only Codex and enables the Responses API, including WebSockets and standalone search. Use `--no-monitor` for plain output.

`codex profile` prints TOML for a named Codex CLI provider. Both commands default to port `18766` independently of the regular listener's `PORT` and `config.json` port. Pass the same `--port` to both commands to override it. To attach a separate dashboard, run `claude-code-proxy monitor --url http://127.0.0.1:18766`. See [Use Codex CLI as the client](/providers/codex/#use-codex-cli-as-the-client) for setup.

## `monitor`

```sh
claude-code-proxy monitor [--url <URL>]
```

Attach a read-only dashboard to a running proxy. The default URL is `http://127.0.0.1:<configured-port>`. No provider login is needed in the dashboard process. `q` and `Ctrl-C` detach without stopping the proxy; multiple dashboards are supported. After a connection failure, the dashboard retains its last snapshot and retries. The proxy accepts monitor reads only from loopback peers; use an SSH port forward for another machine.

## `demo`

```sh
claude-code-proxy demo
```

Opens the monitor with deterministic simulated traffic. It does not bind a network port or contact providers.

## `models`

```sh
claude-code-proxy models [--full]
```

Prints supported IDs grouped by provider. The default output compacts Cursor's runtime catalog. `--full` prints every Cursor alias.

## Provider authentication

The command shape is:

```text
claude-code-proxy <provider> auth <action>
```

| Provider | `login` | `device` | `status` | `logout` |
| --- | --- | --- | --- | --- |
| `codex` | Points to `codex login` | Points to `codex login` | Account, expiry, CLI file | Points to `codex logout` |
| `kimi` | Device code | Unsupported | User, expiry, scope, storage | Delete proxy credential |
| `grok` | Browser PKCE | Device code | Expiry and storage | Delete proxy credential |
| `cursor` | Browser polling flow | Unsupported | Source, claims, expiry | Delete proxy credential |

Examples:

```sh
codex login
claude-code-proxy codex auth status
claude-code-proxy grok auth device
claude-code-proxy kimi auth status
claude-code-proxy cursor auth logout
```

A missing credential makes `auth status` exit with status 1. Other provider command failures exit with status 2. Successful commands exit with status 0.

For Codex, sign out through `codex logout`. For the other providers, logout removes the local proxy-owned credential without revoking the refresh token upstream.

## Codex accounts

```sh
claude-code-proxy codex accounts add <name> [--priority 0-100] [--current | --home <CODEX_HOME> | --device-auth]
claude-code-proxy codex accounts set-priority <name> <0-100>
claude-code-proxy codex accounts list [<column>:asc|desc]
claude-code-proxy codex accounts update
claude-code-proxy codex accounts remove <name>
```

### Register a login

- `add personal --current` links the current file-backed ChatGPT login. `add work --home /path/to/codex-home` links an existing directory containing `auth.json`. Both use the original file in place.
- `add work` starts `codex login` in a new directory reserved for that account. Add `--device-auth` for headless sign-in. The installed Codex CLI handles authentication.
- Each registration has a unique name and login identity. Priority ranges from 0 to 100 and defaults to 0. Replacing the linked login with a different identity invalidates that registration.
- `remove` leaves linked homes intact. For sign-ins created by `accounts add`, it removes the dedicated home and local credentials. Stop a listener using the registration before removing it.

### List and update usage

`list` reads local state. `update` starts the installed Codex CLI app server for each login in sequence and uses [account/rateLimits/read](https://developers.openai.com/codex/app-server/) to refresh weekly usage. It preserves the most recent snapshot on failure and marks failed updates in the table. Codex rate-limit events that include weekly usage also refresh the active login's snapshot during native Responses streams.

| Column | Meaning |
| --- | --- |
| `name` | Registered name |
| `status` | Active, available, unobserved, waiting for reset, invalid login, or update failed |
| `priority` | Routing priority |
| `available_at` | Weekly reset time if exhausted, or current availability |
| `7d` | Weekly usage percentage and local reset time |
| `added_at` | Registration date |

For example, `claude-code-proxy codex accounts list 7d:desc` sorts by weekly usage. Missing weekly usage displays `--`. An asterisk marks a value whose reset time has passed. Column sorts keep accounts with confirmed capacity first.

### Automatic account selection

Run `claude-code-proxy codex serve`. The dedicated listener checks registered
accounts before each request or WebSocket turn. An explicit `CCP_CODEX_AUTH_FILE`
still takes precedence. With no registrations at startup the listener uses the
current Codex CLI login. The regular `serve` and `codex auth status` commands keep
their existing credential paths.

The proxy keeps the current login while it has confirmed weekly capacity,
even if priorities change or a higher-priority login recovers. It also keeps
the current eligible login when no login has confirmed capacity.
For the first login or a replacement, the proxy prefers confirmed capacity,
then higher priority, then higher weekly usage below 98%. It checks for
priority edits and usage updates before each request. Invalid logins and
accounts waiting for a reset are skipped. Only weekly usage counts.

At 98% or higher, the proxy waits until the weekly reset time. If that time
is missing, the account becomes eligible for another check after 15 minutes.
On HTTP 429 or a WebSocket quota rejection before output, the proxy can retry
the request with another login. Each account gets at most one attempt.
The proxy respects `Retry-After`. An HTTP request with a `previous_response_id`
cannot be retried across logins. See [WebSocket continuations](/reference/http-api/)
for how the CLI connection retains its history.

## Claude accounts

Register tokens generated by `claude setup-token` for the Anthropic passthrough:

```sh
claude-code-proxy anthropic accounts add <name> [--priority 0-100]
claude-code-proxy anthropic accounts set-priority <name> <0-100>
claude-code-proxy anthropic accounts list
claude-code-proxy anthropic accounts list priority:desc
claude-code-proxy anthropic accounts list available_at:asc
claude-code-proxy anthropic accounts list 7d:desc
claude-code-proxy anthropic accounts update
claude-code-proxy anthropic accounts remove <name>
```

`add` prompts for one token on standard input; the token is not a command-line
argument. Names must be nonempty and unique. Priorities are integers from 0 to
100 and default to 0, including for existing registrations. `set-priority`
changes the order for the next account selection without interrupting the
current account. `list` displays an aligned table with the following sortable columns.

| Column | Content | Comparison |
| --- | --- | --- |
| `name` | Row number and account name | Account name as text |
| `status` | Last observed selection and authentication status | Displayed status as text |
| `priority` | Configured routing priority | Integer |
| `available_at` | Estimated time the account becomes usable | Time; `今すぐ` precedes future times in ascending order |
| `7d` | Weekly usage percentage and reset time | Numeric usage percentage |
| `7d_oi` | Observed `7d_oi` usage percentage and reset time | Numeric usage percentage |
| `added_at` | Registration date | Full registration timestamp |

`list` defaults to the proxy's selection order using the latest saved usage.
Accounts with confirmed capacity appear first. The current account stays first
while it has confirmed capacity, regardless of priority. The other accounts are
sorted by priority descending, then by the higher usage of `7d` and `7d_oi`
descending. If their maximum usage ties, the higher usage in the other window
comes first. One current window is enough to rank an account.
Accounts with both windows unknown follow all accounts with confirmed capacity,
ordered by priority descending. If all eligible accounts have unknown usage,
the current eligible account stays first.
For equal ranks, the list follows registration order from the current account
with wraparound, as the proxy does when moving to the next candidate.
Temporarily blocked accounts follow in recovery order, with unknown recovery
times last. Accounts needing reauthentication appear at the bottom.

With `list <column>:asc` or `list <column>:desc`, accounts marked `今すぐ` in
`available_at` always appear first. The remaining accounts form a second group,
including those with unknown availability or invalid credentials. The selected
column sorts each group independently. For example, with `list priority:desc`,
an available priority-0 account appears before a blocked priority-100 account.
Within each group, missing column values come last in either direction and equal
values retain registration order. For `available_at`, accounts needing
reauthentication follow those with unknown recovery times. Sorting affects only
the displayed list.

The `available_at` column shows `今すぐ`, an estimated recovery time, `不明`,
or `要再認証`. Recovery waits for the latest reset among exhausted weekly windows. A retry deadline
without quota-window data is not treated as a known reset time. Reset times use
`yyyy/mm/dd hh:mm` in the system's local time zone; `--` means the reset time is
unknown.
Status labels are `稼働中` (selected),
`リセット待ち` (blocked until recovery), and `残あり` (available with observed usage).
Unobserved accounts show `未確認`, and invalid credentials show `認証無効`.
Usage percentages retain the precision of the saved observation. `--` means
unknown and `*` marks a value whose reset time or fallback wait has passed.
Listing accounts makes no
upstream requests and never prints tokens. `remove` deletes the named local
registration without revoking its upstream token. Successful commands, including
an empty `list`, exit with status 0. Empty names or tokens, duplicate names, and
removing an unknown name exit with status 2.

`update` fetches usage for every registered account, saves the results, and prints
the updated list in account selection order. It sends the one-token model request
to one account at a time in registration order. The next probe starts after the
previous response finishes or fails. Each account has a ten-second timeout.
Successful usage responses confirm absent windows; failed or partial rejected
responses retain unobserved windows. Connection failures, server
errors, and responses without usage headers keep the previous usage; 401 and 429
responses also update authentication or block status. A 429 with usage headers
counts as a successful usage update. Partial failures are reported per account
and make the command exit with status 1 after displaying the results. An empty
registry exits successfully without making requests. Updates preserve the last
observed selection. Running proxies import updates while idle, once per second,
and before every account attempt, without a restart. Each account retains its last successful publication
when a later update partially fails.

Keep Claude Code logged in normally. Registered tokens replace the forwarded
`Authorization` header on the Claude route. The default switch threshold is
98%; see [Claude configuration](/reference/configuration/#claude) for the
threshold, account ranking, retry behavior, and logging. Adding or removing accounts
takes effect after restarting the proxy. To replace a token, remove and add its
account again; this moves it to the end of the registration order.

## Development commands

From a source checkout:

```sh
cargo run -- serve
cargo test --all
cargo fmt --all --check
cargo clippy --all-targets -- -D warnings
just check
just docs
```

`just docs` installs the locked documentation dependencies and starts the Astro development server on an available local port.
