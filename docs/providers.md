# Providers and logins

A provider is either a preset or a table in your config.
`--model <preset>/<id>` picks a preset by name, for example
`--model mistral/mistral-large-latest`, and needs no config table.
The preset names are in `reagent --help`.

A table names a provider, its preset and what it overrides:

```toml
[providers.mine]
preset = "mistral"
```

A preset whose key comes from the environment is read from that variable, so a
run with `MISTRAL_API_KEY` set needs no table at all.
`reagent models` lists what a provider serves, and `reagent login <provider>`
saves the login of a provider that has one.
When the last fetch of a provider failed, the model sheet of the TUI adds `list failed` and its age to the row of that provider.

## Blocking models

`block_models` in a provider table lists globs of model ids that provider may not run.
Use it for a provider you keep for small models, so an agent cannot pick a big one from its list:

```toml
[providers.commandcode]
block_models = ["claude-*", "gpt-*", "google/*"]
```

- A glob matches the id as the provider names it, the part after `<provider>/`.
  `*` matches any run of characters, `/` included, and case does not matter.
- A blocked model is left out of `reagent models`, the model sheet of the TUI and the list `reagent acp` offers a client.
- `--model commandcode/claude-fable-5-2`, a model switch in a running session and an ACP model choice fail with `commandcode/claude-fable-5-2 is blocked by block_models in [providers.commandcode]`.
- A profile that sets `block_models` replaces the list of the global file.

## Keys in auth.toml

Keep API keys in `auth.toml`, next to `config.toml` in `~/.config/reagent`.
Tools that edit your settings read `config.toml`, so a key there is in plain view.
`auth.toml` has one table per provider, with the key or a command that prints it:

```toml
[mine]
key = "..."

[openai-work]
cmd = ["doot", "decrypt-entries", "-q", "openai-work"]
```

- A table name is the provider's `login` when its config table sets one, else the provider name.
  Two providers with `login = "x"` share the key of `[x]`.
- Several accounts of one service are several providers, such as `openai-work` and `openai-home`, each with its own table here.
- `cmd` is a program and its arguments, run with no shell.
  Its output, without the whitespace at either end, is the key.
  It runs at most once per process and may take 10 seconds.
  When it fails, the error names the table and the exit status but never what the command printed, so run it by hand to see why.
- The file must be readable by you only (`chmod 600`).
  Only this one file is read, never one in a repo or a profile.

A run takes the first key it finds, in this order:

1. the variable that `--api-key-env` or `api_key_env` names;
2. `auth.toml`;
3. `api_key` in `config.toml` or a profile file;
4. a saved `reagent login`;
5. the preset's own variable, such as `MISTRAL_API_KEY`.

An `api_key` in `config.toml` still works, and each run warns that it belongs in `auth.toml`.
The line a run prints at its start names the source, such as `auth.toml [mine]` or `auth.toml cmd [openai-work]`, never the key.
The files that hold keys and logins are closed to reagent's own tools, as [the sandbox page](sandbox.md#secret-files) says.

## Request headers

A provider table can add headers to each request.
The key of each entry is the header name, and its value is the header value:

```toml
[providers.work.headers]
x-team = "search"
```

`--header name:value` adds one more for a run, and you can give it more than once.
A header that holds a secret goes in the `headers` table of `auth.toml`, as text or as a command that prints it:

```toml
[work]
key = "..."

[work.headers]
x-goog-api-key = "..."
cf-access-client-secret = { cmd = ["doot", "decrypt-entries", "-q", "work-access"] }
```

- A table of `auth.toml` may hold only `headers`, and the key then comes from the other sources above.
  The run still needs a key.
- A header command runs as a key command does: no shell, at most once per process, 10 seconds, and no error shows what it printed.
- When two sources set one name, the first of these wins: `--header`, `auth.toml`, `config.toml`.
- A run with a provider name reads `auth.toml` for its headers even when a variable holds the key, so an error in the file stops the run.
  The key command of that table does not run.
- `authorization`, `x-api-key`, `content-type` and `anthropic-version` are refused, as reagent sets them itself.
- A config header whose name holds the word `key`, `apikey`, `token` or `secret` warns that it belongs in `auth.toml`.

## The mistral preset

`mistral` talks to `https://api.mistral.ai/v1` on the `openai-chat` wire.
Its key comes from `MISTRAL_API_KEY`:

```toml
[providers.mistral]
# key from MISTRAL_API_KEY, or: [mistral] in auth.toml
```

```bash
export MISTRAL_API_KEY=...
reagent -p "fix the failing test" --model mistral/mistral-large-latest
```

Its model list is read from `GET /models` and keeps the models whose
`capabilities.completion_chat` is true and that are not archived.
The context window comes from `max_context_length`, and the prices from
models.dev provider `mistral`.
The reasoning level goes in `reasoning_effort`, and `--reasoning off` sends
`none`; the Mistral Large 4 models take `low`, `medium` and `high` only.
The request carries no `stream_options` field: Mistral does not list it, so the
run reads usage from the last chunk when the endpoint sends one.

## The mistral-vibe preset

`mistral-vibe` is the same endpoint and the same flags, with the key of a
Mistral account that has the Vibe plan.
No environment variable holds that key: `reagent login mistral-vibe` saves it.

```toml
[providers.mistral-vibe]
# key from `reagent login mistral-vibe`, or: [mistral-vibe] in auth.toml
```

```bash
reagent login mistral-vibe
reagent -p "fix the failing test" --model mistral-vibe/mistral-large-latest
```

## The mistral-vibe login

`reagent login mistral-vibe [--no-browser] [--as <name>]` asks the Mistral
console for a sign-in page, shows it, and waits as the account confirms, at most
once every three seconds.
Sign in with the account that has the Vibe plan.
The exchange gives an API key that does not expire, saved in the auth file with
mode 0600 under `mistral-vibe`, or under the name `--as` gives.
A workspace without the Vibe plan fails with a line that says so.

`reagent logout mistral-vibe` removes the key.
Mistral documents no revoke call, so the logout drops the local copy only.

## The muse preset

`muse` talks to `https://api.meta.ai/v1` on the `openai-responses` wire.
Its key comes from `META_API_KEY`, the name the Muse Code CLI reads, and it
looks like `LLM_<digits>_<secret>`.
models.dev names that key `META_MODEL_API_KEY`, so the two names differ.
`api_key_env` in a table picks another.

```toml
[providers.muse]
# key from META_API_KEY, or: [muse] in auth.toml
```

```bash
export META_API_KEY=...
reagent -p "fix the failing test" --model muse/muse-spark-1.3
```

Its model list is read from `GET /models` and keeps the ids that start with
`muse-` and hold neither `-image-` nor `-voice-`.
That drops the asset and image generators, the voice models and the models of
other families in the same list.
The chat models are `muse-wonder-1.0`, `muse-ember-1.0`, `muse-spark-1.3`
and `muse-spark-1.2`, plus a `-contributor` id of `muse-wonder-1.0`,
`muse-spark-1.3` and `muse-spark-1.2`.
The `-contributor` ids cost less because Meta may train on their prompts.
The context window, around one million tokens, the cap on reply tokens and the
prices come from models.dev provider `meta`.
The cap is 131072 on the Spark and Wonder models and 524288 on
`muse-ember-1.0`.

The reasoning level goes in `reasoning.effort`, which takes `minimal`, `low`,
`medium`, `high`, `xhigh` and `max`.
`max` is only on `muse-wonder-1.0`, `muse-ember-1.0` and `muse-spark-1.3`, and
the others stop at `xhigh`.
reagent maps a level a model lacks to the nearest one it takes.
`--reasoning off` sends `minimal`, because every Muse model refuses `none` with
an HTTP 400.
The request never sends `tool_choice` `none`, which Meta refuses, so a forced
last turn leaves the field out.

The Muse Code subscription login is not supported.
Meta's terms, section 3.2, limit that credential to the Muse Code CLI, so a run
needs a pay-as-you-go key from dev.meta.ai.

## A router that picks the model

A router such as `openrouter/free` sends each call to another model.
On the chat wire, each stream chunk names the model that served the call.
When that name differs from the model the request asked for, reagent keeps it for that reply only.
The asked name followed by `-` and a date or build number of at least four digits, such as `gpt-4o-2024-08-06` for `gpt-4o`, counts as the same model.
A name such as `gpt-4o-mini` does not.
The `--json` usage line then has a `served` field with the name.
A plain run prints `reagent: served by <model>` on stderr the first time and each time the name changes.
The TUI shows it as a dim line under the model name in the Context panel.
ACP sends `served by <model>` as a `notice` with severity `info` to an editor that advertises notices.
The name is not written to the session.
