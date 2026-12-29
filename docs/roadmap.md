# Roadmap

cctrail answers one question: how much time and how many tokens each project takes, across Claude
Code, Codex, pi and fx. Tick a phase when done.

- [ ] **2. Fast:** the full history (~11 GB) well under the 27 s baseline; log attempts in
      [perf.md](perf.md).

Drafts, first thoughts only, not agreed for implementation:

- [Swears per model](plans/20261017-swears.md): how often the user swears at each model.
- [Ledger](plans/20261017-ledger.md): parsed history kept by cctrail, so it outlives the logs,
  moves between machines and a run reads only new history.
- [Tail folding](plans/20261017-tail-folding.md): temp dirs and no-git folders in fewer rows.
- [Projects in the interactive view](plans/20261017-tui-projects.md): merge, rename and group
  projects without editing the config.
- [OpenCode](plans/20261017-opencode.md) as another harness.
