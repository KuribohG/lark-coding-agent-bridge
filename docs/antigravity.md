# Antigravity CLI backend

Bridge supports `agy` 1.4.10 or newer as an independent backend for Lark, Slack
and browser conversations. Install [Antigravity CLI](https://antigravity.google/docs/getting-started?tab=cli)
and check `agy --version` in the account that runs Bridge.

## Configure an API provider

An API provider such as high-five can expose both Responses and Gemini native
endpoints. Configure each protocol explicitly; Bridge does not guess a Gemini
URL from a Responses URL or fall back to a Google account.

The following is a partial configuration to merge into your private version 3
TOML. Replace the example host with your provider's actual endpoints and supply
the referenced key in the Bridge environment:

```toml
[model_services.high-five-ai]
protocol = "responses"
baseUrl = "https://gateway.example/v1"
model = "your-responses-model"
apiKey = { source = "env", id = "HIGH_FIVE_API_KEY" }

[model_services.high-five-ai.endpoints.gemini]
baseUrl = "https://gateway.example"
model = "google/gemini-2.5-flash"
contextWindow = 1048576

[agents.agy.launch]
binaryPath = "agy"
# transport = "acp"  # default: full-duplex JSON-RPC (`agy acp`), supports mid-turn steering, `/btw` forks (`agy >= 1.5.23`), & native images (built-in model IDs only)

[agents.agy.run]
provider = "high-five-ai"          # or "native" to keep agy's own Google login
model = "google/gemini-2.5-flash"  # sent verbatim; no provider prefix required
effort = "low"
```

`run.provider` and `run.model` are independent: the model id is forwarded to the
selected service verbatim, so any model that service serves works without a
bridge change. With no `provider` set, the sole service exposing a Gemini
endpoint is bound automatically; several candidates are an error instead of a
guess, and `provider = "native"` keeps agy on its own account instead of
silently falling back to it.

The Gemini `baseUrl` is the server root: agy adds `/v1beta/models/...` itself.
Do not append `/v1`, `/v1beta`, or `/responses` to that root unless the provider
explicitly requires that prefix before the SDK's path. Provider model IDs are
preserved, including namespaces such as `google/`. `contextWindow` is required
for custom Antigravity models and must match the model's total context limit;
the number above is an example for the named Gemini family, not a limit applied
to every future model.

Start a browser conversation with:

```sh
lark-channel-bridge web --agent agy --workspace /absolute/project --config /absolute/private/config.toml
```

For a Lark profile, use `profile create <name> --agent agy`, or select Antigravity
in the setup UI. `LARK_CHANNEL_AGY_BIN` overrides binary discovery. Existing
profiles can select the backend through the usual engine controls, subject to
their access policy. Existing Lark profiles must explicitly allow `full` access
through `profiles.<name>.permissions.defaultAccess` and `maxAccess`; permissions
do not belong in the model/run settings.

The model/provider picker offers the endpoint's default model and can refresh
the provider's model catalog. Catalog failure leaves manual model IDs usable.
No Gemini model version is hardcoded in the adapter: new provider models are
usable by typing their model ID with the provider selected.

Credentials are resolved from the selected service's environment/file reference
and passed only through the child environment. The adapter uses session-local
`--settings`, `GEMINI_API_KEY`, and `GOOGLE_GEMINI_BASE_URL`; it does not rewrite
your Antigravity settings or copy credentials into generated files. Arbitrary
extra request headers are rejected for this binding because agy does not expose
a corresponding native setting.

## Native Google authentication

Without a Bridge-managed provider (`provider = "native"`, or no service
configured at all), agy uses its own Google account login or native API-key
configuration. Complete account login in a terminal before headless use.
Bridge leaves the native account/configuration directory under agy's control;
there is no fabricated home-directory override. A failed provider request is
reported, not retried with another account.

## Execution contract

- Default `transport = "acp"` (`[agents.agy.launch]`): runs one `agy acp`
  JSON-RPC 2.0 stdio server per run (`input: 'active-turn'`). Follow-up messages
  sent while a turn is active steer the running turn via `session/prompt`,
  images are attached natively as base64 content blocks, conversation forks
  (`session/fork`, used by `/btw`, requiring `agy >= 1.5.23`; ephemeral forks
  clean up their throwaway saved conversation via `agy conversations clean`)
  and protocol-level cancellation (`session/cancel`) are supported, and host
  system instructions are injected through
  `_meta.antigravity.systemPrompt.append`. Note: `agy acp` does not load
  `customModelsConfig` aliases and only accepts Antigravity's built-in model
  IDs (which still route through `GOOGLE_GEMINI_BASE_URL` + `GEMINI_API_KEY`).
- Optional `transport = "stream-json"`: one prompt is submitted on stdin per
  process, supporting `--settings` `customModelsConfig` and `[1m]` custom model
  aliases. Replies and tool activity use `stream-json`; only `result.response`
  is the final answer. Text sent during an active task queues for the next turn
  because the headless protocol does not supply a correlated active-turn
  acknowledgement.
- The native conversation ID is persisted and explicitly resumed with
  `session/resume` (`acp`) or `--conversation` (`stream-json`). Shared working
  directories never imply “resume latest.”
- Stop uses `session/cancel` (`acp`) or SIGINT (`stream-json`), followed by
  bounded process-tree termination. Runs with a deadline use the existing
  independent deadline supervisor.
- On Linux and macOS, active runs of both transports execute under the detached
  run host (`bin/run-host.mjs`), so a bridge restart detaches without
  interrupting `agy` and reattaches to replay journaled output (or deliver a
  result that finished while no bridge was attached).
- Only `full` access is advertised. The CLI can silently ignore an unavailable
  sandbox, so Bridge rejects `read-only` and `workspace` instead of claiming
  those restrictions are enforced.
- In `stream-json` mode, native headless approval/control requests and
  conversation forks are not supported, and images are supplied as absolute
  local file references for agy's tools. Permission denials appear in progress
  and tool results; exit code zero alone is not a completion signal.
- Token usage comes from native metadata. Some API-key runs report zero usage;
  Bridge does not invent an estimate.

## Validation

The regular suite checks protocol translation, provider binding, session
isolation, cancellation, deadlines and the shared Pi process driver with fake
executables. A real provider check is explicitly opt-in:

```sh
LARK_TEST_AGY_BINARY=/absolute/path/agy \
LARK_TEST_AGY_PROVIDERS=/absolute/private/provider-map.json \
LARK_TEST_AGY_WORKSPACE=/absolute/private/smoke-workspace \
LARK_TEST_AGY_MODEL=high-five-ai/google/gemini-2.5-flash \
pnpm exec vitest run tests/integration/agent/agy-native.test.ts
```

The JSON file contains a map of provider names to the same service objects as
`model_services`, with credential references only. The test prints a marker
through a terminal tool and recalls it in a resumed conversation. It does not
connect a messaging account or deploy Bridge.
