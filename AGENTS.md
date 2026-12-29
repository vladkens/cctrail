# cctrail

A CLI and terminal UI for macOS, Linux and Windows that reads the local history of Claude Code, Codex, pi and fx and reports, per project, active time, tokens and estimated cost. Agents carry out each change end to end by following this file.

Each fact has one source, which this file points to: what cctrail does, the config and the history's locations are `readme.md` and `cctrail --help`, prices `src/pricing.tsv`, dependencies `Cargo.toml`, checks the `Makefile`, what comes next `docs/roadmap.md`.

## Scope

- History is read only: never write into `~/.claude`, `~/.codex`, `~/.pi` or `~/.fx`. cctrail writes only its cache (`~/.cache/cctrail`), the file `cctrail export` names and, on `cctrail import`, its data directory (`~/.local/share/cctrail`).
- The network is only for the price catalog: on `cctrail update-pricing`, and in the background once a day (`CCTRAIL_NO_UPDATE=1` turns that off; tests set it).
- An event is priced at its day's rate, never at today's. `scripts/pricing-history.py` builds the catalog from the models.dev git history, and `pricing.yml` publishes it daily.
- Add another harness only on request, as its own `src/parser/<harness>.rs`.
- Change the CLI and the JSON output (`schema_version`) only with the person's approval.
- Prefer a small own routine to a dependency: no clap, table or color crates. Change dependencies only with `cargo add` / `cargo remove` / `cargo upgrade`, never by hand.

## Code

- Start every `.rs` file with the line `// Copyright (c) vladkens | MIT License | https://github.com/vladkens/cctrail`.
- History is untrusted input: harnesses change formats and leave truncated lines. Skip what doesn't parse, never panic or fail the run on it.
- Comment only what the code can't say: a harness's format quirk with the version that introduced it, an accounting rule. Write code that reads like the code around it.
- Helper scripts go in `scripts/`, kebab-case, Python run with `uv run`.

## Tests

- `make check` (format; clippy with warnings denied) and `make test` run before every commit.
- Tokens, sessions, active time and first/last activity must not drift: `make compare REF=<main's binary>` checks the totals on the local history. A change in them is a bug unless the person approved it; the PR says which rule moved what.
- Unit-test what breaks silently: deduplication, subagent linking, fork replay, activity windows and their split, date ranges, config mapping, pricing. `tests/` runs the CLI on `tests/fixtures/`.
- Fixtures are small synthetic JSONL written by hand. Never commit real history or excerpts of it.
- Speed is measured with `make bench` on the full history, and every attempt is logged in `docs/perf.md`.

## Workflow

- Every change reaches `main` through a pull request from a `feat/<name>` branch; the person reviews and squash-merges it.
- Before committing, run `make check` and `make test`. `make prepare` rewrites files: not a check.
- Make each commit one meaningful change a person can check: one short lowercase line, no body, docs updated in the same commit.
- The repository is public: never put the person's own numbers (costs, tokens, hours) or private project names in PRs, commits or docs.
- Keep multi-step work as a checklist in `docs/plans/yyyymmdd-<name>.md`, only ticking it during the work; when done, add `Done: yyyy-mm-dd` on top and a short `## Result`, and move it to `docs/plans/completed/`.
- Ask the person only when the numbers or the CLI must change, a dependency is needed, or the request is ambiguous. Otherwise decide and say so in your report.
- Keep docs to `readme.md`, `cctrail --help`, `AGENTS.md`, `changelog.md` (written only in a release) and `docs/`. No progress journals, run logs or disclaimer paragraphs.
