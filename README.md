# rust-graph-workflows

A Rust server that runs **agents** defined in config files. An agent is a graph of **pieces**
joined by edges. Other services call it over HTTP. Claude Code calls it as an MCP server, where
each agent shows up as a tool.

Three words:

- A **piece** is one step: a model call, a generator, a script, an approval, a file, or a run of
  another agent (once, or for each item of a list).
- An **agent** is a config file that wires pieces together. It has a version and a changelog.
- An **environment** is the keys, tools and data an agent runs with, and which agents are loaded.

Every step leaves a record, and records are kept forever. A run that pauses for a person's
answer can be resumed later from those records, by any process.

## Quick start

```sh
cargo install --path .
cp -r examples my-agents && cd my-agents
cp environment.example.toml environment.toml   # point it at your keys and library
rgw check                                      # load every agent, list keys found
rgw agents sound-effect                        # inputs, changelog and a Mermaid diagram
rgw run hello topic="a lighthouse in a storm"
```

`rgw` finds the environment from `--env <file>`, then `RGW_ENV`, then `./environment.toml`.

## Agent configs

```toml
name = "voice-line"
version = "0.1.0"
description = "Speak one line, review it, keep it."
changelog = ["0.1.0: first version."]

[[inputs]]
name = "line"
description = "The words."

[[pieces]]
id = "speak"
kind = "generator"
generator = "elevenlabs.tts"
[pieces.asset]                     # the library asset this writes a new version of
id = "{{ inputs.id }}"
name = "{{ inputs.name }}"
what = "{{ inputs.line }}"
kind = "voice"
project = "{{ vars.project }}"
[pieces.params]
text = "{% if steps.review.decision == 'edit' %}{{ steps.review.text }}{% else %}{{ inputs.line }}{% endif %}"
voice = "{{ inputs.voice }}"

[[pieces]]
id = "review"
kind = "approval"
review = "speak"

[[edges]]
from = "speak"
to = "review"
[[edges]]
from = "review"
on = "edit"                        # an approval's answer
to = "speak"                       # a loop
```

- **Edges.** The edges out of a piece are tried in order, and the first one that matches is taken.
  `when = "<expression>"` is a condition, and `on = "retry"` matches an approval's answer. An edge
  with neither always matches. An edge back to an earlier piece makes a loop. `to = "end"`, or no
  matching edge, finishes the run. Edges `from = "start"` pick the first piece by condition.
  Each piece may run `max_visits` times (6 by default).
- **Templates** use Jinja syntax. They can read `inputs`, `steps.<piece>` (each piece's latest
  output), `history.<piece>` (every visit's output, oldest first, for pieces in a loop), `visits`,
  `vars` (from the environment) and `run` (`id`, `usd` for this run, `spent_usd` and `budget_usd`
  for it and every run it started, `depth`). A string that is exactly one `{{ expression }}` keeps
  its type, so a number stays a number. `fromjson` turns text holding JSON into a value.
- **Inputs** are `string`, `number`, `integer`, `boolean`, `array`, `object` or `any`. Arrays and
  objects can be given as JSON text on the command line.
- **Outputs.** `[outputs]` maps names to templates. The finished run returns them.
- **Budget.** `budget_usd = 25` at the top of a config lets a run of that agent, with every run it
  starts, spend up to that much (known USD), if the environment's `limits.max_budget_usd` allows
  it. Without it, `limits.run_usd` applies to the whole tree.

## Pieces

| kind | does | output |
|---|---|---|
| `model` | a text model through `anthropic`, `openrouter` or `claude-code`, chosen per piece; `json = true` parses the reply, `schema` asks for structured output | `text`, `json`, `json_error`, `model` |
| `generator` | makes or fetches an asset and writes it into the library | `asset` (`id@vN`), `assets`, `file`, `sha256`, ... |
| `script` | runs a command (arguments are templates; `stdin` sends data; `json = true` parses what it prints) | `stdout`, `stderr`, `code`, `json` |
| `approval` | pauses until a person answers `approve`, `edit`, `retry` or `stop` | `decision`, `text`, `pick`, `asset` |
| `agent` | a model that uses tools in a loop until it's done; the tools come from an app's MCP server over HTTP | `text`, `calls`, `turns`, `seconds`, `model` |
| `call` | runs another agent once | `run_id`, `outputs` |
| `map` | runs another agent once for each item of a list, several at a time, and collects what they return | `outputs` (in order), `runs`, `count`, `done`, `failed`, `not_run`, `seconds` |
| `file` | reads, writes or appends a file as `text`, `json` or `jsonl` | read: `text` or `json`, `exists`, `sha256`; write: `path`, `bytes`, `sha256` |

**Model pieces.** `schema = { ... }` is a JSON schema the reply must follow (structured output on
`anthropic` and `claude-code`; `response_format` on `openrouter`). `on_bad_json = "null"` records a
reply that isn't the JSON asked for (`json` is null, `json_error` says why) instead of failing the
run, so a map can count it. The system prompt is cached on `anthropic` (`cache = false` to stop).
`timeout_secs` (600 by default). `model` and `effort` are templates too, so a run's inputs can
choose them.

**The `claude-code` provider** runs the local `claude` program in print mode, on its own login (a
subscription or a key): no tools, no session saved, and by default none of the machine's
customisations (`--safe-mode`), started in a quiet temporary folder. The system prompt goes in a
file and the prompt on standard input, so neither is limited by the command line. The cost it
reports is the list price of the tokens used, so budgets count it like an API call. Set the
program with `[claude_code] command = "..."` in the environment.

**Map and call pieces** start runs of other agents. Each child is a run with its own record that
names its parent (`parent`, `parent_piece`, `parent_index`); `rgw status` lists only the parents.
Children share the parent's budget: once it is spent, no more children start, and the map says
how many did not run.

```toml
[[pieces]]
id = "score"
kind = "map"
agent = "score-one"                 # the agent each item runs through
over = "steps.load.json.items"      # an expression for the list
concurrency = 6                     # at most this many at once (4 by default)
on_error = "keep"                   # a failed child is recorded and the rest go on; or "fail"
[pieces.inputs]
item = "{{ item }}"                 # templates also read `item` and `index`
prompt = "{{ steps.propose.text }}"
```

**File pieces** take paths relative to the environment file's folder. `write` writes beside the
file and renames, so a reader never sees half a file; `append` with `jsonl` adds one line per
value (or per item of a list). `missing = "null"` reads a file that isn't there as nothing.

Generators (`rgw generators` lists their parameters):

- `elevenlabs.tts`: text to speech. Audio tags such as `[whispering]` work on `eleven_v4`.
- `elevenlabs.voice_design`: design a voice from a description. Each preview is saved as a version.
- `elevenlabs.voice_save`: save the chosen preview as a permanent voice.
- `elevenlabs.sfx`: sound effects, including seamless loops.
- `elevenlabs.music`: music.
- `freesound.search` and `freesound.fetch`: sourced sounds, limited to CC0 and CC BY. The licence
  and the credit are recorded with the sound.
- `image`: images through OpenRouter or OpenAI.

An **agent** piece lets the app that owns the state define what the model may do, while the Crew
runs the loop, keeps the record and counts the cost. The app serves MCP as JSON-RPC over HTTP
(`initialize`, `tools/list`, `tools/call`); the piece sends `Authorization: Bearer <token>`, and the
token is never recorded. Only `anthropic` for now.

```toml
[[pieces]]
id = "act"
kind = "agent"
provider = "anthropic"
model = "claude-sonnet-5-5"
effort = "low"
max_turns = 10                      # model turns before it gives up
system = "..."
prompt = "{{ inputs.request }}"
[pieces.tools]
mcp = "{{ inputs.console }}/api/agent/mcp"
token = "{{ inputs.token }}"
# allow = ["get_table", "damage"]   # only these tools
```

Each tool call is recorded in the step's output (`calls`: tool, input, result, error). The assistant's
turns go back to the model unchanged, and the tools and system prompt are cached.

An approval's answer becomes feedback on the asset version it is about. `approve` also marks that
version as chosen. If an approval reviews several pieces, `latest = true` reviews only the one
that ran most recently.

## Records

The environment's `runs_dir` holds:

- `runs/<yyyymm>/<run id>.jsonl`: one line per event. The start records the agent, its config
  version (the git commit of the config file, and whether it had uncommitted changes) and the
  inputs. After every step there is a record of the resolved prompt and its sha256, the inputs,
  outputs, model, cost, time taken and any asset made (`id@vN`). Pauses, answers and the finish
  are recorded too.
- `configs/<sha256>.toml`: the exact config text each run used. A paused run resumes on the
  config it started with, even if the file has changed since.
- `blobs/<sha256>.txt`: any text of 8 KB or more in a record (a long prompt, a big input) is kept
  here once and recorded as `{"$blob": sha256, "bytes": n}`. Many runs that share a long prompt
  store it once; reading a record puts the text back.
- `deliveries.jsonl` and `elevenlabs-ledger.jsonl`.

Each run reports its cost when it finishes or pauses: known USD plus ElevenLabs characters. If a
call has no price on record, the report says so.

## The library

Generators write into an asset library folder, and never overwrite or delete anything in it:

```
<library>/assets/store/<id>/v001/<file>    one folder per version
<library>/assets/records/<id>.json         what it is, every version, how each was made, feedback
<library>/keys/tags.json                   the only tag words allowed
<library>/tools/library.py                 optional: `check` after writing, `build` after a run
```

### In a bucket

With a `[library_bucket]` table in the environment, the library lives in an S3 bucket, and the
folder named by `library` becomes this machine's working copy. Every machine that points at the
same bucket shares one library: an asset generated anywhere lands in the bucket.

```toml
[library_bucket]
name = "my-library-bucket"
prefix = "library"          # the bucket's library/ mirrors the library folder exactly
region = "ap-southeast-2"   # optional
# profile = "work"          # optional; otherwise AWS's usual chain: env, `aws login`, SSO, EC2 role
```

- Generators write the file and then the record to the bucket, both under conditions: a version's
  file is written only if nothing is there yet, and the record only if it is unchanged since it
  was read. Two machines writing the same asset at once both keep their versions. Then both are
  copied into the working copy, so reviews and delivery work as before.
- Reading a version downloads its file into the working copy if it isn't there, and checks its
  sha256 against the record.
- The tag vocabulary is read from the bucket, so every machine uses the same words.
- `rgw library pull` brings records, keys and documents down (stored files come down when used).
  `rgw library push` sends new and changed files up; stored files are only ever added.
  `.well-sync.json` in the folder remembers what was last synced, so an edit that has not been
  synced is never overwritten: it is reported as a conflict instead.
- `rgw library store <id> <folder> [--into sub] [--only ext,...] [--skip ext,...]` keeps a whole
  folder in the store as one set (`assets/store/<id>/...`), eight files at a time. It only ever adds:
  a file already there at the same size is skipped, so a stopped upload can be run again. It writes
  the set's `MANIFEST.json` (sha256 and size per file) and leaves the record to you.
- Credentials are never written anywhere. Give the bucket versioning, and deny deleting old
  versions in its policy, to make "never delete" hold at the bucket too.

A new attempt at the same thing is a new version of the same id. Each version records its
provider, model, full request (never a key), inputs, `sha256`, `bytes` and cost. The record is the
asset's history and its feedback. This tool edits only records whose `origin.tool` names it.

**Delivering** is its own deliberate step. `rgw deliver <id>[@vN] <target>` copies a chosen version
into a named target folder. Generating never delivers anything.

## Using it

- **CLI:** `run`, `resume <run> approve|edit|retry|stop --text ... --pick v2`, `rerun <run>` (run a
  failed step again), `status [--waiting]`, `deliver`, `batch <file>`, `agents`, `check`,
  `library pull|push|store`.
- **Claude Code (MCP over stdio):**
  `claude mcp add --scope user graph-workflows --env RGW_ENV=<path to environment.toml> -- rgw mcp`.
  Each agent becomes a tool. The other tools are `status`, `resume`, `rerun`, `deliver`, `batch`
  and `agents`.
- **HTTP:** `rgw serve` listens on 127.0.0.1 only and serves:

  | Method | Path | What it does |
  |---|---|---|
  | `GET` | `/agents` | list the agents |
  | `POST` | `/agents/{name}/runs` | start a run (inputs as the JSON body) |
  | `GET` | `/runs` | list runs |
  | `GET` | `/runs/{id}` | one run |
  | `POST` | `/runs/{id}/resume` | answer a paused run |
  | `POST` | `/deliver` | copy a chosen asset to a target |
  | `POST` | `/batch` | run a prep list |
  | `POST` | `/mcp` | MCP as JSON-RPC |

- **Browse the library:** `rgw serve` also serves a read-only browser at `/library/` (and
  `/apps/library/`, for a proxy such as RIDGE): how the library is stored, every asset with its tags,
  record, versions and feedback, and a folder view of its files with previews. Pictures get small
  thumbnails; sound plays; FBX, OBJ (with its .mtl, and Minecraft-style texture names), glTF/GLB and
  STL open in a 3D viewer (three.js, loaded from a CDN). Files come from the working copy, or from the
  bucket into `<library>/.cache/`, once per machine.
- **Batch prep lists:** put one item per line, either as `<agent>: key=value | key=value` or as
  `<agent>: free description`. A free description is turned into the agent's inputs by the
  environment's `batch_model`. Each item runs until it finishes or waits for review.
- **Review from a phone:** with a `[review]` table in the environment, every pause writes a form
  into a folder-based form server (`forms/`, `answers/`, `downloads/`). `rgw serve` (or
  `rgw reviews`) applies the answers.

## Limits

- `limits.elevenlabs_budget_characters` with `limits.elevenlabs_budget_since` stops ElevenLabs
  calls once that many characters have been used since that time. The count comes from
  ElevenLabs' own usage statistics, which cover speech, sound effects, music and voice design.
- `limits.run_usd` stops a run, with every run it started, once they have spent that much in known
  USD. `limits.max_budget_usd` is the most an agent's own `budget_usd` may ask for.
- `limits.concurrent = { claude-code = 4, anthropic = 8 }` allows at most that many calls at once
  to a provider, across every run in the process.
- `[retry]` (`attempts = 4`, `base_secs = 2`, `max_secs = 60`): a model call that meets a rate
  limit, an overload, a server error or a dropped connection is tried again, waiting longer each
  time (the provider's own `retry-after` wins).
- `[prices."<model>"]` takes `input_per_mtok` and `output_per_mtok`, and optionally
  `cache_read_per_mtok` and a dearer long-prompt tier: `above_tokens`, `input_per_mtok_above`,
  `output_per_mtok_above`.
- An agent config that fails to load is reported by `rgw check` and leaves the others working.
- Keys are read only from the files the environment names. Key values are removed from any error
  text before it is shown or recorded.
