# claude-code-proxy

Claude Code, powered by **OpenAI Codex**, **Kimi**, **Grok**, **OpenCode Go**,
or **Cursor Agent**.

Docs: <https://claude-code-proxy.raine.dev>

LLM docs: <https://claude-code-proxy.raine.dev/llms.txt>

<img src="meta/claude-code-screenshot-2026-07.webp" alt="Claude Code running through claude-code-proxy" />

<a href="https://aventasks.dev/">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="https://aventasks.dev/readme/aven-banner-dark.webp">
    <img src="https://aventasks.dev/readme/aven-banner-light.webp" alt="aven: one task queue for you and your coding agents" width="100%">
  </picture>
</a>

<sub>Also from the author of claude-code-proxy: <a href="https://aventasks.dev/"><b>aven</b></a>, one
queue for every project, with a keyboard-driven TUI for you and a CLI for your
agents.</sub>

## Why?

Claude Code remains an excellent coding harness, with strong tools, skills,
hooks, subagents, and editor integrations. claude-code-proxy keeps that client
experience while translating its Anthropic API traffic for subscription-backed
provider services.

One local process handles provider authentication, model-based routing,
protocol translation, streaming responses, and diagnostics. The built-in
monitor shows sessions, active and recent requests, errors, token usage, and
throughput.

## Quick start with Codex

Install on macOS or Linux:

```sh
brew install raine/claude-code-proxy/claude-code-proxy
```

Or use the release installer:

```sh
curl -fsSL https://raw.githubusercontent.com/raine/claude-code-proxy/main/scripts/install.sh | bash
```

Windows and other prebuilt artifacts are available from
[GitHub Releases](https://github.com/raine/claude-code-proxy/releases).

Sign in with the Codex CLI using a **ChatGPT Plus or Pro account**, not an
OpenAI API account. The proxy reads the credentials the Codex CLI stores in
`~/.codex/auth.json` and has no Codex login of its own:

```sh
codex login
```

Start the proxy in one terminal:

```sh
claude-code-proxy serve
```

For a background service, use `claude-code-proxy serve --no-monitor` and attach
from another terminal with `claude-code-proxy monitor`. Closing an attached
dashboard leaves the proxy running.

Start Claude Code in another:

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:18765 \
ANTHROPIC_AUTH_TOKEN=unused \
ANTHROPIC_MODEL=gpt-6-sol[1m] \
ANTHROPIC_SMALL_FAST_MODEL=gpt-6-luna[1m] \
CLAUDE_CODE_AUTO_COMPACT_WINDOW=272000 \
CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC=1 \
CLAUDE_CODE_DISABLE_NONSTREAMING_FALLBACK=1 \
  claude
```

See [Getting started](https://claude-code-proxy.raine.dev/getting-started/)
for the complete first session.

Optional Codex image generation and editing can reuse the same ChatGPT login:

```sh
CCP_CODEX_IMAGES_API=1 claude-code-proxy serve
curl http://127.0.0.1:18765/v1/images/generations \
  -H 'Content-Type: application/json' \
  -d '{"prompt":"A paper-cut fox","model":"gpt-image-2"}'
```

The opt-in Images API returns base64 image data and consumes the signed-in account's image quota. Image prompts and payloads are excluded from traffic captures. See the [HTTP API](https://claude-code-proxy.raine.dev/reference/http-api/) for generation and edit schemas.

## Use Codex CLI through the local proxy

After `codex login`, create a separate CLI profile once. The dedicated Codex
listener defaults to `127.0.0.1:18766`. The regular Claude Code proxy can keep
running on port 18765.

```sh
claude-code-proxy codex profile > "${CODEX_HOME:-$HOME/.codex}/ccp.config.toml"
claude-code-proxy codex serve
```

Run `codex -p ccp -m gpt-6-sol` in another terminal. The profile contains no
credentials. The proxy uses registered logins or the current Codex CLI login
for WebSocket and HTTP Responses, standalone web search, and remote compaction v2. Only Codex starts
in this mode. See the [Codex guide](docs/src/content/docs/providers/codex.md)
for profile support and how to use the regular `serve` command instead.

### Named Codex accounts

Link your current Codex CLI login in place. To add another account, run
`accounts add` without `--current` and complete the separate sign-in.

```sh
claude-code-proxy codex accounts add personal --current
claude-code-proxy codex accounts add work --priority 80
claude-code-proxy codex accounts update
claude-code-proxy codex accounts list
claude-code-proxy codex accounts set-priority personal 100
```

Start the dedicated listener with `claude-code-proxy codex serve`. It keeps
the current eligible login while weekly usage is below 98%, even if a
higher-priority login becomes available. For the first login or a replacement,
it prefers confirmed capacity, then higher priority, then the least weekly
allowance left.
See [Codex accounts](docs/src/content/docs/reference/command-reference.md#codex-accounts)
for usage, recovery and account removal.

## Claude and Codex on one proxy

`claude-*` models and the `opus`, `sonnet`, and `haiku` aliases are relayed to
`api.anthropic.com` byte for byte with Claude Code's own subscription login, so
no Anthropic API key is needed. `gpt-*` models go to Codex through the ChatGPT
login above. Both run in the same session and can be switched mid-conversation
with `/model`; reasoning from the previous backend is carried across the switch
as tagged text.

Leave `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_API_KEY` unset. Claude Code forwards
its subscription login only when no explicit token is present; setting either
one sends that value instead and the Claude route returns 401.

```sh
ANTHROPIC_BASE_URL=http://127.0.0.1:18765 \
ANTHROPIC_DEFAULT_OPUS_MODEL=claude-opus-4-8 \
ANTHROPIC_DEFAULT_SONNET_MODEL=gpt-6-astra \
  claude
```

`/model opus` then uses the Claude subscription and `/model gpt-6-astra` uses
the ChatGPT subscription. `CCP_ANTHROPIC_BASE_URL` overrides the Anthropic
upstream. Codex credentials are read from `~/.codex/auth.json`; `CODEX_HOME` or
`CCP_CODEX_AUTH_FILE` points the proxy at another file, and refreshed tokens are
written back so the Codex CLI keeps working.

Claude Code turns on its `/effort` menu by matching the model id against its own
patterns, so a `gpt-*` id gets no effort menu until its capabilities are declared
as a custom picker entry:

```sh
export ANTHROPIC_CUSTOM_MODEL_OPTION="gpt-6-astra"
export ANTHROPIC_CUSTOM_MODEL_OPTION_SUPPORTED_CAPABILITIES="effort,xhigh_effort,max_effort"
```

### Multiple Claude accounts

For each Claude subscription account, run `claude setup-token`, then register
the resulting token under a unique name:

```sh
claude-code-proxy anthropic accounts add personal
claude-code-proxy anthropic accounts add work --priority 80
claude-code-proxy anthropic accounts set-priority work 100
claude-code-proxy anthropic accounts list
```

Each `add` command reads the token from standard input. Keep Claude Code logged
in normally, with `ANTHROPIC_AUTH_TOKEN` and `ANTHROPIC_API_KEY` unset. Restart
the proxy after adding or removing accounts. Once accounts are registered, the
proxy replaces the forwarded `Authorization` header with the selected token.

For each Claude request, the proxy checks weekly capacity. It keeps the
current account while it has confirmed capacity, even if priorities change
or a higher-priority account recovers.

For the first request or when a replacement is needed, the proxy prefers
confirmed capacity, then higher priority (0–100, default 0), then the least
weekly allowance left. It compares the higher usage of `7d` and `7d_oi` first,
then the other window. One observed window is enough to confirm capacity.
If all eligible accounts have unknown usage, the proxy keeps the current one.
Equal ranks follow registration order from the current account.
`CCP_ANTHROPIC_ACTIVE_ACCOUNT=work` breaks a tie at startup.

`anthropic accounts list` shows accounts in this selection order using saved
usage. Blocked accounts follow in order of recovery, and invalid accounts appear last.

An account reaching **98%** usage in either weekly window waits for recovery.
Set `CCP_ANTHROPIC_SWITCH_THRESHOLD=0.95` (or `95`) to switch earlier.
When every valid account is waiting, the proxy returns HTTP 429 with
`Retry-After` set to the earliest recovery.

On HTTP 429, the proxy retries the same request with the next available account,
trying each account at most once. If all candidates reject the request, it returns
the last upstream 429. Other requests can still use accounts with available weekly
quota and no active retry deadline. An upstream `Retry-After` sets that account's
retry deadline. The proxy returns a 401 immediately and marks the account invalid
until a successful explicit usage refresh or restart. If all registered accounts
are invalid, subsequent requests use Claude Code's original login.

The selected account, block reason, and retries appear in `proxy.log` as
`anthropic_account_selected`, `anthropic_account_blocked`,
`anthropic_account_invalid`, and `anthropic_account_retry`. Selection events show
both `registeredAccountCount` (the current registration file) and
`loadedAccountCount` (the running proxy). `registrationReloadRequired: true`
means registrations changed and a restart is needed. Counts also show eligible,
blocked, and invalid accounts, with `allAccountsUnavailable` when none are eligible.

Usage snapshots are stored separately, one JSON file per account, under
`<state-root>/anthropic/accounts/` (for example,
`~/.local/state/claude-code-proxy/anthropic/accounts/first.json`). They include
the last observed utilization, observation time, and reset time for `7d`
and `7d_oi`. At server startup, the proxy refreshes every registered account with
one small Fable request (`max_tokens: 1`) before accepting client requests. This
consumes a small amount of allowance and can start an unused five-hour window.
The observations update both the snapshots and the account pool; the probes do
not advance the preferred account. Failed probes do not prevent startup, and
unknown windows remain `null`. Read-only commands such as `models` do not probe
accounts or overwrite snapshots. During normal traffic, snapshots are saved in
the background without delaying responses; pending updates for the same account
are combined into the newest snapshot. Startup and normal shutdown wait for
pending saves. See
[Files and storage](docs/src/content/docs/reference/files-and-storage.md)
for snapshot freshness, refresh logs, and field details.

`anthropic accounts update` also updates the running proxy while it is idle.
A local watcher imports saved observations once per second without upstream
requests. Updates are also checked before each request attempt, including 429
failover, so an update arriving during a request can unblock its next account.
Fresh observations release cached blocks without restarting the proxy. Updates are retained per account, and each quota window has its own
observation order so unrelated responses cannot discard pending Fable updates.
Changing `anthropic.switchThreshold` in the configuration file also takes effect
before the next Claude request, while an existing 429 retry deadline is retained.

Switching accounts
can lose prompt-cache reuse and increase usage on the next request. With no
registered accounts, the proxy forwards Claude Code's login as before.

## Providers

| Provider     | Account                        | Model selection                                 |
| ------------ | ------------------------------ | ----------------------------------------------- |
| Claude       | Claude subscription (Claude Code's login or registered accounts) | `claude-*` models and the `opus`, `sonnet`, `haiku` aliases |
| Codex        | ChatGPT Plus or Pro            | Registered `gpt-*` models, `-fast`/`-ultrafast` |
| Kimi         | kimi.com with Kimi Code access | `kimi-for-coding` and aliases                   |
| Grok         | grok.com                       | Registered Grok models                          |
| OpenCode Go  | OpenCode Go subscription       | Non-conflicting IDs and `opencode-go/<model-id>` |
| Cursor Agent | Cursor account                 | Cursor aliases and `cursor:<model-id>` prefixes |

Run `claude-code-proxy models` for the current catalog or
`claude-code-proxy models --full` for every dynamic Cursor alias.

> [!WARNING]
> The proxy accepts local requests without client authentication. It binds to
> `127.0.0.1` by default. Protect any non-loopback listener with a firewall or
> authenticating reverse proxy. Provider subscriptions, model access, terms,
> and account enforcement remain under each provider's control. Unofficial
> clients may carry account risk.

## Documentation

- [What is claude-code-proxy?](https://claude-code-proxy.raine.dev/)
- [Choosing a provider](https://claude-code-proxy.raine.dev/providers/choosing-a-provider/)
- [Configure Claude Code](https://claude-code-proxy.raine.dev/using/configure-claude-code/)
- [Models and routing](https://claude-code-proxy.raine.dev/using/models-and-routing/)
- [Monitor TUI](https://claude-code-proxy.raine.dev/using/monitor-tui/)
- [Troubleshooting](https://claude-code-proxy.raine.dev/using/troubleshooting/)
- [Command reference](https://claude-code-proxy.raine.dev/reference/command-reference/)
- [Configuration](https://claude-code-proxy.raine.dev/reference/configuration/)
- [HTTP API](https://claude-code-proxy.raine.dev/reference/http-api/)
- [Compatibility and limitations](https://claude-code-proxy.raine.dev/reference/compatibility-and-limitations/)
- [For coding agents](https://claude-code-proxy.raine.dev/using/for-coding-agents/)

## Related projects

- [aven](https://github.com/raine/aven): local-first task management for power
  users and agents
- [claude-history](https://github.com/raine/claude-history): search Claude Code
  conversation history from the terminal
- [git-surgeon](https://github.com/raine/git-surgeon): non-interactive
  hunk-level git staging for coding agents
- [workmux](https://github.com/raine/workmux): parallel coding tasks in git
  worktrees and tmux
- [consult-llm](https://github.com/raine/consult-llm): consult other AI models
  from an agent workflow

## License

[MIT](LICENSE)
