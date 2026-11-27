# rust-graph-workflows

A Rust server that runs **agents** defined in config files. An agent is a graph of **pieces**
joined by edges. Other services call it over HTTP. Claude Code calls it as an MCP server, where
each agent shows up as a tool.

Three words:

- A **piece** is one step: a model call, a generator, a script, or an approval.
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
- **Templates** use Jinja syntax. They can read `inputs`, `steps.<piece>` (each piece's output),
  `vars` (from the environment) and `run`. A string that is exactly one `{{ expression }}` keeps
  its type, so a number stays a number.
- **Outputs.** `[outputs]` maps names to templates. The finished run returns them.

## Pieces

| kind | does | output |
|---|---|---|
| `model` | a text model through `anthropic` or `openrouter`, chosen per piece; `json = true` parses the reply | `text`, `json`, `model` |
| `generator` | makes or fetches an asset and writes it into the library | `asset` (`id@vN`), `assets`, `file`, `sha256`, ... |
| `script` | runs a command (arguments are templates) | `stdout`, `stderr`, `code` |
| `approval` | pauses until a person answers `approve`, `edit`, `retry` or `stop` | `decision`, `text`, `pick`, `asset` |
| `agent` | a model that uses tools in a loop until it's done; the tools come from an app's MCP server over HTTP | `text`, `calls`, `turns`, `seconds`, `model` |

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
- `limits.run_usd` stops a run once it has spent that much in known USD.
- Keys are read only from the files the environment names. Key values are removed from any error
  text before it is shown or recorded.
