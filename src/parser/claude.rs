// Copyright (c) vladkens | MIT License | https://github.com/vladkens/cctrail

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use rayon::prelude::*;
use serde::Deserialize;
use serde_json::Value;

use super::{
  AgentCall, Content, Obj, Replies, Text, Val, inherit_roots, jsonl, jsonl_files, own_words,
  parse_ts,
};
use crate::model::{Event, Provider, Session, Speed, Ts, Usage};
use crate::swear::Dict;

// MARK: Lines

#[derive(Deserialize, Default)]
#[serde(default)]
struct Line {
  #[serde(rename = "type")]
  kind: Val,
  cwd: Val,
  timestamp: Val,
  #[serde(rename = "requestId")]
  request: Val,
  uuid: Val,
  #[serde(rename = "isMeta")]
  meta: Val,
  #[serde(rename = "isSidechain")]
  sidechain: Val,
  #[serde(rename = "isApiErrorMessage")]
  api_error: Val,
  effort: Val,
  #[serde(rename = "perTurnEffort")]
  turn_effort: Val,
  message: Obj<Message>,
  #[serde(rename = "toolUseResult")]
  result: Obj<ToolResult>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Message {
  id: Val,
  model: Val,
  content: Content<Block>,
  usage: Obj<RawUsage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct Block {
  #[serde(rename = "type")]
  kind: Val,
  id: Val,
  name: Val,
  tool_use_id: Val,
  text: Text,
  input_text: Text,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct ToolResult {
  #[serde(rename = "agentId")]
  agent_id: Val,
  usage: Obj<RawUsage>,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct RawUsage {
  #[serde(rename = "type")]
  kind: Val,
  input_tokens: Val,
  cache_creation_input_tokens: Val,
  cache_read_input_tokens: Val,
  output_tokens: Val,
  cache_creation: Obj<CacheCreation>,
  iterations: Content<RawUsage>,
  speed: Val,
  service_tier: Val,
}

#[derive(Deserialize, Default)]
#[serde(default)]
struct CacheCreation {
  ephemeral_5m_input_tokens: Val,
  ephemeral_1h_input_tokens: Val,
}

impl RawUsage {
  fn usage(&self) -> Usage {
    let cache = self.cache_creation.0.as_ref();
    let cache_5m = cache.map_or(0, |x| x.ephemeral_5m_input_tokens.int());
    let cache_1h = cache.map_or(0, |x| x.ephemeral_1h_input_tokens.int());
    let mut usage = Usage {
      input: self.input_tokens.int(),
      cache_write_5m: match cache_5m.saturating_add(cache_1h) {
        0 => self.cache_creation_input_tokens.int(),
        _ => cache_5m,
      },
      cache_write_1h: cache_1h,
      cache_read: self.cache_read_input_tokens.int(),
      output: self.output_tokens.int(),
      reasoning: 0,
    };
    // Advisor model calls report their tokens inside the main message's usage.
    for x in self.iterations.blocks().filter(|x| x.kind.str() == Some("advisor_message")) {
      usage += x.usage();
    }
    usage
  }

  /// `speed`, else `service_tier`, as Python's `speed or service_tier`.
  fn speed(&self) -> Option<Speed> {
    let value = if self.speed.truthy() { &self.speed } else { &self.service_tier };
    value.str().and_then(Speed::parse)
  }
}

// MARK: Files

/// A spawned agent's usage from its tool result, used when its own log is missing.
struct Fallback {
  id: String,
  ts: Option<Ts>,
  /// Where in its session's events the result came.
  at: usize,
  usage: Usage,
  speed: Option<Speed>,
  /// How many working directories its session had logged then.
  dirs: usize,
}

struct Parsed {
  path: PathBuf,
  session: Session,
  /// Each working directory the log moved to and the index of its first event.
  dirs: Vec<(usize, String)>,
  calls: Vec<AgentCall>,
  fallbacks: Vec<Fallback>,
}

#[derive(Clone, PartialEq, Eq, Hash)]
enum TurnKey {
  Message(String, Option<String>),
  Anonymous(String),
}

/// Sessions under each root's `projects` (or the root itself); agents carry their main session's
/// root and working directory. A session found in several roots (a copied profile) is read from the
/// root with its longest main log, agents included, and skipped in the others.
pub fn parse(roots: &[PathBuf], swears: Option<&Dict>) -> Vec<Session> {
  let files: Vec<(usize, PathBuf)> = roots
    .iter()
    .map(|x| match x.join("projects") {
      projects if projects.is_dir() => projects,
      _ => x.to_path_buf(),
    })
    .enumerate()
    .flat_map(|(i, x)| jsonl_files(&[x]).into_iter().map(move |x| (i, x)))
    .collect();

  // A file's session: its own stem for a main log, its main log's for an agent.
  let key = |path: &Path| {
    let main = session_dir(path).unwrap_or_else(|| path.with_extension(""));
    main.file_name().map(|x| x.to_string_lossy().to_string()).unwrap_or_default()
  };
  let mut best: HashMap<String, (u64, usize)> = HashMap::new();
  for (root, path) in files.iter().filter(|x| session_dir(&x.1).is_none()) {
    let size = std::fs::metadata(path).map_or(0, |x| x.len());
    let x = best.entry(key(path)).or_insert((size, *root));
    if size > x.0 {
      *x = (size, *root);
    }
  }
  let files: Vec<PathBuf> = files
    .into_iter()
    .filter(|(root, path)| best.get(&key(path)).is_none_or(|x| x.1 == *root))
    .map(|x| x.1)
    .collect();

  let mut parsed: Vec<Parsed> = files.par_iter().map(|x| parse_file(x, swears)).collect();
  let mut agents: HashMap<(PathBuf, String), usize> = HashMap::new();
  for (i, x) in parsed.iter().enumerate() {
    let Some(dir) = session_dir(&x.path).filter(|_| !x.session.is_main) else { continue };
    agents.insert((dir.clone(), x.session.id.clone()), i);
    if let Some(id) = tool_use_id(&x.path) {
      agents.insert((dir, id), i);
    }
  }

  let mut parents: HashMap<usize, usize> = HashMap::new();
  for i in 0..parsed.len() {
    let path = &parsed[i].path;
    let dir = match parsed[i].session.is_main {
      true => Some(path.with_extension("")),
      false => session_dir(path),
    };
    if let Some(dir) = dir {
      link_agents(i, &dir, &agents, &mut parsed, &mut parents);
    }
  }

  let mut seen: HashSet<(usize, String)> = HashSet::new();
  for parent in 0..parsed.len() {
    let fallbacks = std::mem::take(&mut parsed[parent].fallbacks);
    let mut stamps = vec![];
    for x in fallbacks {
      let logged =
        parsed[parent].calls.iter().any(|c| c.resolved && c.agent_id.as_ref() == Some(&x.id));
      if logged || !seen.insert((parent, x.id.clone())) {
        continue;
      }
      // A result without usage (a background agent's `async_launched`, a skill's `forked`) is no
      // agent's work: its time stays the spawning session's, under the model answering there.
      if x.usage.total() == 0 {
        stamps.extend(x.ts.map(|ts| (x.at, ts, x.dirs)));
        continue;
      }
      parents.insert(parsed.len(), parent);
      let mut session = Session::new(&x.id, false, "unknown", Provider::Claude);
      let usage = Some(x.usage);
      session.events.push(Event { ts: x.ts, usage, speed: x.speed, ..Default::default() });
      // The agent worked where its parent was when it returned.
      let dir = x.dirs.checked_sub(1).and_then(|i| parsed[parent].dirs.get(i));
      let dirs = dir.map(|x| (0, x.1.clone())).into_iter().collect();
      let calls = vec![];
      parsed.push(Parsed { path: PathBuf::new(), session, dirs, calls, fallbacks: vec![] });
    }
    let x = &mut parsed[parent];
    for (at, ts, dirs) in stamps.into_iter().rev() {
      x.session.events.insert(at.min(x.session.events.len()), Event::activity(ts));
      // The directories logged after it start an event later.
      x.dirs.iter_mut().skip(dirs).for_each(|d| d.0 += 1);
    }
  }

  // An agent that logged no directory works in its main session's first project.
  let (mut sessions, dirs): (Vec<Session>, Vec<_>) = parsed
    .into_iter()
    .map(|mut x| {
      // A directory no event was logged in counts nowhere; events before the first are in it.
      let n = x.session.events.len();
      let ends: Vec<usize> = x.dirs.iter().skip(1).map(|d| d.0).chain([n]).collect();
      let dirs = x.dirs.into_iter().zip(ends).enumerate();
      let dirs = dirs.filter(|(i, (d, end))| *end > if *i == 0 { 0 } else { d.0 });
      let dirs = project_dirs(&dirs.map(|x| x.1.0).collect::<Vec<_>>());
      if let Some(d) = dirs.first() {
        x.session.workdir = d.1.clone();
      }

      (x.session, dirs)
    })
    .unzip();
  inherit_roots(&mut sessions, &parents);
  let mut sessions: Vec<Session> =
    sessions.into_iter().zip(dirs).flat_map(|(x, dirs)| split_by_dir(x, &dirs)).collect();
  sessions.retain(|x| !x.events.is_empty());
  sessions
}

/// A session per project its log moved to: Claude Code's shell keeps a `cd`, each line its `cwd`.
fn split_by_dir(mut session: Session, dirs: &[(usize, String)]) -> Vec<Session> {
  if let [(_, dir)] = dirs {
    session.workdir = dir.clone();
  }

  if dirs.len() < 2 {
    return vec![session];
  }

  let mut events = std::mem::take(&mut session.events).into_iter();
  let mut out: Vec<Session> = vec![];
  for (i, (at, dir)) in dirs.iter().enumerate() {
    // Events before the first logged directory are in it.
    let n =
      dirs.get(i + 1).map_or(usize::MAX, |x| x.0).saturating_sub(if i == 0 { 0 } else { *at });
    let i = match out.iter().position(|x| x.workdir == *dir) {
      Some(i) => i,
      None => {
        out.push(Session { workdir: dir.clone(), ..session.clone() });
        out.len() - 1
      }
    };
    out[i].events.extend(events.by_ref().take(n));
  }

  out
}

/// Each run's project: a directory of projects the log went down from takes the one before or
/// after.
fn project_dirs(dirs: &[(usize, String)]) -> Vec<(usize, String)> {
  let below = |x: &str, dir: &str| {
    let dir = dir.trim_end_matches(['/', '\\']);
    x.len() > dir.len() + 1 && x.starts_with(dir) && x[dir.len()..].starts_with(['/', '\\'])
  };
  let mut holds: HashMap<&str, bool> = HashMap::new();
  let mut out: Vec<(usize, &str, bool)> = vec![];
  for (at, dir) in dirs {
    let holds = *holds.entry(dir).or_insert_with(|| {
      let holds = dirs.iter().any(|x| below(&x.1, dir)) && Path::new(dir).is_dir();
      holds && crate::workdir::repository(dir).is_none()
    });
    out.push((*at, dir, holds));
  }

  let mut last = None;
  for x in out.iter_mut() {
    match (x.2, last) {
      (true, Some(dir)) => (x.1, x.2) = (dir, false),
      (true, None) => {}
      (false, _) => last = Some(x.1),
    }
  }

  let mut next = None;
  for x in out.iter_mut().rev() {
    match (x.2, next) {
      (true, Some(dir)) => x.1 = dir,
      (true, None) => {}
      (false, _) => next = Some(x.1),
    }
  }

  out.into_iter().map(|x| (x.0, x.1.to_string())).collect()
}

fn parse_file(path: &Path, swears: Option<&Dict>) -> Parsed {
  let stem = path.file_stem().map(|x| x.to_string_lossy()).unwrap_or_default();
  let id = stem.strip_prefix("agent-").unwrap_or(&stem);
  let id = if id.is_empty() { "unknown" } else { id };
  let is_agent = path.components().any(|x| x.as_os_str() == "subagents");
  let mut session = Session::new(id, !is_agent, "unknown", Provider::Claude);
  // An agent's prompts are a model's.
  let swears = swears.filter(|_| !is_agent);
  let mut calls = vec![];
  let mut fallbacks = vec![];
  let mut dirs: Vec<(usize, String)> = vec![];
  let mut turns: HashMap<TurnKey, usize> = HashMap::new();
  let mut replies = Replies::default();

  jsonl(path, |line: Line, raw| {
    if let Some(cwd) = line.cwd.str()
      && dirs.last().is_none_or(|x| x.1 != cwd)
    {
      dirs.push((session.events.len(), cwd.to_string()));
    }
    match line.kind.str() {
      Some("assistant") => {
        record_assistant(&mut session, &mut calls, &mut turns, &line);
        let model = line.message.0.as_ref().and_then(|x| x.model.str());
        // Claude Code's own messages (an interruption, an error) name the model `<synthetic>`.
        if swears.is_some()
          && let Some(x) = model.filter(|x| *x != "<synthetic>")
          && !line.sidechain.truthy()
          && !line.api_error.truthy()
        {
          replies.answer(x);
        }
      }
      Some("user") if !line.meta.truthy() => {
        let n = session.events.len();
        record_user(&mut session, &mut calls, &mut fallbacks, dirs.len(), &line);
        if let Some(dict) = swears
          && let Some(ts) = session.events.get(n).and_then(|x| x.ts)
          && let Some(words) = prompt(raw)
        {
          replies.prompt(&mut session.events[n], dict, ts, &words);
        }
      }
      _ => {}
    }
    true
  });
  replies.finish(&mut session.events);
  Parsed { path: path.to_path_buf(), session, dirs, calls, fallbacks }
}

/// One API response spans several lines (one per content block); merge them into one event.
fn record_assistant(
  session: &mut Session,
  calls: &mut Vec<AgentCall>,
  turns: &mut HashMap<TurnKey, usize>,
  line: &Line,
) {
  let Some(message) = &line.message.0 else { return };
  record_spawns(calls, &message.content);
  let id = message.id.str();
  let request = line.request.str();
  let anonymous = request.filter(|x| !x.is_empty()).or(line.uuid.str());
  let key = match (id, anonymous) {
    (Some(id), _) => Some(TurnKey::Message(id.to_string(), request.map(String::from))),
    (None, Some(x)) => Some(TurnKey::Anonymous(x.to_string())),
    (None, None) => None,
  };

  let index = match key.as_ref().and_then(|x| turns.get(x)) {
    Some(x) => *x,
    None => {
      session.events.push(Event {
        ts: parse_ts(&line.timestamp),
        identity: id.map(|x| (x.to_string(), request.map(String::from))),
        sidechain: line.sidechain.truthy(),
        failed: line.api_error.truthy(),
        ..Default::default()
      });
      let index = session.events.len() - 1;
      if let Some(key) = key {
        turns.insert(key, index);
      }
      index
    }
  };

  let event = &mut session.events[index];
  event.failed |= line.api_error.truthy();
  event.sidechain |= line.sidechain.truthy();
  if event.model.is_none() {
    event.model = message.model.str().map(String::from);
  }
  if event.effort.is_none() {
    event.effort = line.turn_effort.str().or(line.effort.str()).map(String::from);
  }
  if let Some(raw) = &message.usage.0 {
    let usage = raw.usage();
    if event.usage.is_none_or(|x| usage.total() > x.total()) {
      event.usage = Some(usage);
    }
    event.speed = raw.speed().or(event.speed);
  }
}

fn record_user(
  session: &mut Session,
  calls: &mut [AgentCall],
  fallbacks: &mut Vec<Fallback>,
  dirs: usize,
  line: &Line,
) {
  let Some(message) = &line.message.0 else { return };
  let mut results = message.content.blocks().filter(|x| x.kind.str() == Some("tool_result"));
  if let Some(first) = results.next() {
    let Some(result) = &line.result.0 else { return };
    let Some(id) = result.agent_id.str() else { return };
    if let Some(tool_id) = first.tool_use_id.str().filter(|x| !x.is_empty())
      && let Some(call) = calls.iter_mut().find(|x| x.tool_id == tool_id)
    {
      call.agent_id = Some(id.to_string());
    }
    let raw = result.usage.0.as_ref();
    fallbacks.push(Fallback {
      id: id.to_string(),
      ts: parse_ts(&line.timestamp),
      at: session.events.len(),
      usage: raw.map(|x| x.usage()).unwrap_or_default(),
      speed: raw.and_then(|x| x.speed()),
      dirs,
    });
    return;
  }
  if is_user_text(&message.content)
    && let Some(ts) = parse_ts(&line.timestamp)
  {
    session.events.push(Event::activity(ts));
  }
}

/// A prompt's own words, none for one Claude Code wrote in the user's name: a summary of compacted
/// history, a background task's notification, an interruption, a prompt of the SDK or of an agent
/// logged in its main session.
fn prompt(raw: &[u8]) -> Option<String> {
  let x: Value = serde_json::from_slice(raw).ok()?;
  let human = |x: &Value| x.as_str().is_none_or(|x| x == "human");
  if x["isSidechain"] == true
    || x["isCompactSummary"] == true
    || x["entrypoint"].as_str().is_some_and(|x| x.starts_with("sdk"))
    || matches!(x["promptSource"].as_str(), Some("system" | "sdk"))
    || !human(&x["turnOrigin"])
    || !human(&x["origin"]["kind"])
  {
    return None;
  }
  own_words(&x["message"]["content"]).filter(|x| !x.starts_with("[Request interrupted by user"))
}

fn is_user_text(content: &Content<Block>) -> bool {
  match content {
    Content::Text(x) => x.has_text(),
    Content::Blocks(_) => content.blocks().any(|x| {
      let text = if x.text.truthy() { x.text } else { x.input_text };
      text.has_text()
    }),
    Content::Other(_) => false,
  }
}

fn record_spawns(calls: &mut Vec<AgentCall>, content: &Content<Block>) {
  for block in content.blocks().filter(|x| x.kind.str() == Some("tool_use")) {
    let Some(id) = block.id.str().filter(|x| !x.is_empty()) else { continue };
    let spawns = matches!(block.name.str(), Some("Agent" | "Task"));
    if spawns && !calls.iter().any(|x| x.tool_id == id) {
      calls.push(AgentCall::new(id));
    }
  }
}

/// The session directory an agent file belongs to: the parent of its `subagents` directory.
fn session_dir(path: &Path) -> Option<PathBuf> {
  let dir = path.ancestors().skip(1).find(|x| x.file_name().is_some_and(|x| x == "subagents"))?;
  dir.parent().map(Path::to_path_buf)
}

/// The spawning tool call's id from the agent's `<agent>.meta.json`.
fn tool_use_id(path: &Path) -> Option<String> {
  #[derive(Deserialize, Default)]
  #[serde(default)]
  struct Meta {
    #[serde(rename = "toolUseId")]
    tool_use_id: Val,
  }

  let data = std::fs::read(path.with_extension("meta.json")).ok()?;
  let meta = serde_json::from_slice::<Obj<Meta>>(&data).ok()?.0?;
  meta.tool_use_id.str().map(String::from)
}

fn link_agents(
  parent: usize,
  dir: &Path,
  agents: &HashMap<(PathBuf, String), usize>,
  parsed: &mut [Parsed],
  parents: &mut HashMap<usize, usize>,
) {
  let calls: Vec<(usize, String)> = parsed[parent]
    .calls
    .iter()
    .enumerate()
    .filter(|(_, x)| !x.resolved)
    .map(|(i, x)| (i, x.agent_id.clone().filter(|x| !x.is_empty()).unwrap_or(x.tool_id.clone())))
    .collect();
  for (i, key) in calls {
    let Some(&child) = agents.get(&(dir.to_path_buf(), key)) else { continue };
    parsed[parent].calls[i].resolved = true;
    if let std::collections::hash_map::Entry::Vacant(e) = parents.entry(child) {
      e.insert(parent);
      link_agents(child, dir, agents, parsed, parents);
    }
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn fixtures(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures").join(name)
  }

  fn total(sessions: &[Session]) -> u64 {
    sessions.iter().flat_map(|x| &x.events).filter_map(|x| x.usage).map(|x| x.total()).sum()
  }

  #[test]
  fn reads_typed_prompts_only() {
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/swears/claude/projects");
    // Tool results, meta lines, slash commands and their output, notifications, a summary, an
    // interruption, sidechain and SDK prompts and an agent's are no prompts; reminders are cut:
    // `wtf is this`, `fix the tests please`, `ну блядь, опять`.
    let (opus, sonnet) = ("claude-opus-4-6", "claude-sonnet-4-5");
    let expected = [(opus, 3, 1), (opus, 4, 0), (sonnet, 3, 1)];
    let sessions = parse(std::slice::from_ref(&root), Some(&super::super::tests::dict()));
    // The copied file holds the prompt too: counting it once is up to the view.
    assert_eq!(
      super::super::tests::prompts(&sessions),
      [&expected[..], &[(sonnet, 3, 1)]].concat()
    );
    // The reports keep no prompts.
    let sessions = parse(&[root], None);
    assert!(sessions.iter().flat_map(|x| &x.events).all(|x| x.prompt.is_none()));
  }

  #[test]
  fn links_subagent_to_main_root() {
    let sessions = parse(&[fixtures("claude/projects")], None);
    let main = sessions.iter().find(|x| x.is_main).unwrap();
    let agent = sessions.iter().find(|x| !x.is_main).unwrap();

    assert_eq!(agent.root_id, main.id);
    assert_eq!(agent.workdir, "/repo");
    assert_eq!(main.workdir, "/repo");
  }

  #[test]
  fn keeps_one_copy_of_sidechain_usage() {
    let sessions = parse(&[fixtures("claude_dedupe/projects")], None);
    let events = crate::metrics::billable_events(&sessions);
    let total: u64 =
      events.iter().map(|(s, e)| sessions[*s].events[*e].usage.unwrap().total()).sum();
    assert_eq!(total, 80);
  }

  #[test]
  fn uses_tool_result_when_agent_log_is_missing() {
    let dir = std::env::temp_dir().join(format!("cctrail-claude-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let lines = [
      r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/repo", "message": {"content": [{"type": "tool_use", "id": "tool", "name": "Agent"}], "usage": {}}}"#,
      r#"{"type": "user", "timestamp": "2026-01-01T00:00:01Z", "message": {"content": [{"type": "tool_result", "tool_use_id": "tool"}]}, "toolUseResult": {"agentId": "agent", "usage": {"input_tokens": 2, "output_tokens": 3}}}"#,
      r#"{"type": "user", "timestamp": "2026-01-01T00:00:02Z", "cwd": "/other", "message": {"content": "next"}}"#,
      r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:03Z", "cwd": "/other", "message": {"content": [{"type": "tool_use", "id": "tool2", "name": "Agent"}], "usage": {}}}"#,
      r#"{"type": "user", "timestamp": "2026-01-01T00:00:04Z", "cwd": "/other", "message": {"content": [{"type": "tool_result", "tool_use_id": "tool2"}]}, "toolUseResult": {"agentId": "agent2", "usage": {"input_tokens": 7}}}"#,
    ];
    std::fs::write(dir.join("main.jsonl"), lines.join("\n")).unwrap();

    let sessions = parse(std::slice::from_ref(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
    let main = sessions.iter().find(|x| x.is_main).unwrap();
    // Each agent works where its parent was when it returned.
    for (id, dir, tokens) in [("agent", "/repo", 5), ("agent2", "/other", 7)] {
      let agent = sessions.iter().find(|x| x.id == id).unwrap();
      assert_eq!(agent.root_id, main.id);
      assert_eq!((agent.workdir.as_str(), total(std::slice::from_ref(agent))), (dir, tokens));
    }
  }

  #[test]
  fn follows_the_shell_between_projects() {
    let dir = std::env::temp_dir().join(format!("cctrail-claude-cd-{}", std::process::id()));
    // A directory of projects, which is no repository, and two repositories in it.
    let code = dir.join("code");
    for x in ["app/.git", "app/src", "web/.git"] {
      std::fs::create_dir_all(code.join(x)).unwrap();
    }

    let path = |x: &str| code.join(x).to_string_lossy().to_string();
    let line = |n: u64, cwd: &str| {
      let cwd = serde_json::to_string(cwd).unwrap();
      format!(
        r#"{{"type": "assistant", "timestamp": "2026-01-01T00:00:0{n}Z", "cwd": {cwd}, "message": {{"id": "m{n}", "usage": {{"input_tokens": {}}}}}}}"#,
        1 << n
      )
    };
    let app = serde_json::to_string(&path("app")).unwrap();
    let lines = [
      line(0, &path("")),
      line(1, &path("app")),
      format!(
        r#"{{"type": "assistant", "timestamp": "2026-01-01T00:00:01Z", "cwd": {app}, "message": {{"id": "call", "content": [{{"type": "tool_use", "id": "t", "name": "Agent"}}], "usage": {{}}}}}}"#
      ),
      format!(
        r#"{{"type": "user", "timestamp": "2026-01-01T00:00:01Z", "cwd": {app}, "message": {{"content": [{{"type": "tool_result", "tool_use_id": "t"}}]}}, "toolUseResult": {{"agentId": "x"}}}}"#
      ),
      line(2, &path("app/src")),
      line(3, &path("")),
      line(4, &path("web")),
    ];
    let logs = dir.join("projects/p");
    std::fs::create_dir_all(logs.join("s/subagents")).unwrap();
    std::fs::write(logs.join("s.jsonl"), lines.join("\n")).unwrap();
    // An agent's log without a working directory.
    let agent = r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:01Z", "message": {"id": "a", "usage": {"input_tokens": 32}}}"#;
    std::fs::write(logs.join("s/subagents/agent-x.jsonl"), agent).unwrap();

    let sessions = parse(std::slice::from_ref(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(sessions.iter().all(|x| x.root_id == "s"));
    // `~/Code` counts in the first project, then in the one before; the agent in the first one.
    let mut dirs: Vec<(String, bool, u64)> = sessions
      .iter()
      .map(|x| (x.workdir.clone(), x.is_main, total(std::slice::from_ref(x))))
      .collect();
    dirs.sort();
    let expected = [(path("app"), false, 32), (path("app"), true, 3), (path("app/src"), true, 12)];
    assert_eq!(dirs, [&expected[..], &[(path("web"), true, 16)]].concat());
  }

  #[test]
  fn skips_a_directory_without_events() {
    let dir = std::env::temp_dir().join(format!("cctrail-claude-empty-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("s/subagents")).unwrap();
    // A first line in `/a` logs no event; the work and the agent's launch are in `/b`.
    let lines = [
      r#"{"type": "attachment", "cwd": "/a"}"#,
      r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/b", "message": {"id": "m", "content": [{"type": "tool_use", "id": "t", "name": "Agent"}], "usage": {"input_tokens": 1}}}"#,
      r#"{"type": "user", "timestamp": "2026-01-01T00:00:01Z", "cwd": "/b", "message": {"content": [{"type": "tool_result", "tool_use_id": "t"}]}, "toolUseResult": {"agentId": "x"}}"#,
    ];
    std::fs::write(dir.join("s.jsonl"), lines.join("\n")).unwrap();
    // The agent's log names no directory.
    let agent = r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:01Z", "message": {"id": "a", "usage": {"input_tokens": 2}}}"#;
    std::fs::write(dir.join("s/subagents/agent-x.jsonl"), agent).unwrap();

    let sessions = parse(std::slice::from_ref(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
    let mut dirs: Vec<(&str, bool)> =
      sessions.iter().map(|x| (x.workdir.as_str(), x.is_main)).collect();
    dirs.sort();
    assert_eq!(dirs, [("/b", false), ("/b", true)]);
  }

  #[test]
  fn counts_events_before_the_first_directory_in_it() {
    let dir = std::env::temp_dir().join(format!("cctrail-claude-late-{}", std::process::id()));
    std::fs::create_dir_all(dir.join("s/subagents")).unwrap();
    // The launch logs no directory; the first one comes on a line without an event.
    let lines = [
      r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:00Z", "message": {"id": "m", "content": [{"type": "tool_use", "id": "t", "name": "Agent"}], "usage": {"input_tokens": 1}}}"#,
      r#"{"type": "user", "timestamp": "2026-01-01T00:00:01Z", "cwd": "/a", "message": {"content": [{"type": "tool_result", "tool_use_id": "t"}]}, "toolUseResult": {"agentId": "x"}}"#,
    ];
    std::fs::write(dir.join("s.jsonl"), lines.join("\n")).unwrap();
    let agent = r#"{"type": "assistant", "timestamp": "2026-01-01T00:00:01Z", "message": {"id": "a", "usage": {"input_tokens": 2}}}"#;
    std::fs::write(dir.join("s/subagents/agent-x.jsonl"), agent).unwrap();

    let sessions = parse(std::slice::from_ref(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
    let mut dirs: Vec<(&str, bool)> =
      sessions.iter().map(|x| (x.workdir.as_str(), x.is_main)).collect();
    dirs.sort();
    assert_eq!(dirs, [("/a", false), ("/a", true)]);
  }

  #[test]
  fn keeps_a_launch_without_usage_in_its_session() {
    let dir = std::env::temp_dir().join(format!("cctrail-claude-async-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let call = |n: u8, name: &str| {
      format!(
        r#"{{"type": "assistant", "timestamp": "2026-01-01T00:00:0{n}Z", "message": {{"id": "m{n}", "model": "claude-opus-4-6", "content": [{{"type": "tool_use", "id": "t{n}", "name": "{name}"}}], "usage": {{"input_tokens": 1}}}}}}"#
      )
    };
    let result = |n: u8, result: &str| {
      format!(
        r#"{{"type": "user", "timestamp": "2026-01-01T00:00:0{n}Z", "message": {{"content": [{{"type": "tool_result", "tool_use_id": "t{}"}}]}}, "toolUseResult": {result}}}"#,
        n - 1
      )
    };
    // A background agent and a forked skill, whose logs aren't linked, report no usage; an agent
    // without a log does.
    let lines = [
      r#"{"type": "user", "timestamp": "2026-01-01T00:00:00Z", "cwd": "/repo", "message": {"content": "go"}}"#.to_string(),
      call(1, "Agent"),
      result(2, r#"{"status": "async_launched", "isAsync": true, "agentId": "a1", "usage": null}"#),
      call(3, "Skill"),
      result(4, r#"{"status": "forked", "agentId": "a2", "usage": {"input_tokens": 0}}"#),
      call(5, "Agent"),
      result(6, r#"{"agentId": "a3", "usage": {"input_tokens": 2, "output_tokens": 3}}"#),
    ];
    std::fs::write(dir.join("main.jsonl"), lines.join("\n")).unwrap();

    let sessions = parse(std::slice::from_ref(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
    assert_eq!(sessions.len(), 2);
    assert_eq!(total(&sessions), 8);
    let main = sessions.iter().find(|x| x.is_main).unwrap();
    // The launches' times follow the response that made them, so its model takes them.
    let start = main.events[0].ts.unwrap();
    let events: Vec<_> = main
      .events
      .iter()
      .map(|x| ((x.ts.unwrap() - start) / 1_000_000, x.model.is_some()))
      .collect();
    assert_eq!(events, [(0, false), (1, true), (2, false), (3, true), (4, false), (5, true)]);
    let agent = sessions.iter().find(|x| !x.is_main).unwrap();
    assert_eq!((agent.id.as_str(), total(std::slice::from_ref(agent))), ("a3", 5));
  }

  #[test]
  fn keeps_a_launch_in_the_directory_it_was_logged_in() {
    let dir = std::env::temp_dir().join(format!("cctrail-claude-launch-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let prompt = |n: u8, cwd: &str| {
      format!(
        r#"{{"type": "user", "timestamp": "2026-01-01T00:00:0{n}Z", "cwd": "{cwd}", "message": {{"content": "go"}}}}"#
      )
    };
    let call = |n: u8, cwd: &str| {
      format!(
        r#"{{"type": "assistant", "timestamp": "2026-01-01T00:00:0{n}Z", "cwd": "{cwd}", "message": {{"id": "m{n}", "content": [{{"type": "tool_use", "id": "t{n}", "name": "Agent"}}], "usage": {{"input_tokens": 1}}}}}}"#
      )
    };
    let result = |n: u8, cwd: &str| {
      format!(
        r#"{{"type": "user", "timestamp": "2026-01-01T00:00:0{n}Z", "cwd": "{cwd}", "message": {{"content": [{{"type": "tool_result", "tool_use_id": "t{}"}}]}}, "toolUseResult": {{"status": "async_launched", "agentId": "a{n}"}}}}"#,
        n - 1
      )
    };
    // Launches logged before a move and after one, the latter the only line in its directory.
    let lines = [
      prompt(0, "/a"),
      call(1, "/a"),
      result(2, "/a"),
      prompt(3, "/b"),
      call(4, "/b"),
      result(5, "/c"),
      prompt(6, "/d"),
    ];
    std::fs::write(dir.join("main.jsonl"), lines.join("\n")).unwrap();

    let sessions = parse(std::slice::from_ref(&dir), None);
    std::fs::remove_dir_all(&dir).unwrap();
    let start = sessions.iter().flat_map(|x| &x.events).filter_map(|x| x.ts).min().unwrap();
    let mut dirs: Vec<(&str, Vec<i64>)> = sessions
      .iter()
      .map(|x| {
        let secs = x.events.iter().map(|e| (e.ts.unwrap() - start) / 1_000_000).collect();
        (x.workdir.as_str(), secs)
      })
      .collect();
    dirs.sort();
    let expected = [("/a", vec![0, 1, 2]), ("/b", vec![3, 4]), ("/c", vec![5]), ("/d", vec![6])];
    assert_eq!(dirs, expected);
  }

  #[test]
  fn keeps_the_longest_copy_across_roots() {
    let base = std::env::temp_dir().join(format!("cctrail-claude-copies-{}", std::process::id()));
    let line = |id: &str, n: u64| {
      format!(
        r#"{{"type": "assistant", "timestamp": "2026-01-01T00:00:0{n}Z", "message": {{"id": "{id}", "usage": {{"input_tokens": {n}}}}}}}"#
      )
    };
    let write = |path: PathBuf, lines: &[String]| {
      std::fs::create_dir_all(path.parent().unwrap()).unwrap();
      std::fs::write(path, lines.join("\n")).unwrap();
    };
    // `a` has the shorter main log and its own agent; `b` the longer one without the agent.
    write(base.join("a/s.jsonl"), &[line("m1", 1)]);
    write(base.join("a/s/subagents/agent-x.jsonl"), &[line("x1", 4)]);
    write(base.join("b/s.jsonl"), &[line("m1", 1), line("m2", 2)]);
    for roots in [["a", "b"], ["b", "a"]] {
      let sessions = parse(&roots.map(|x| base.join(x)), None);
      assert_eq!((sessions.len(), total(&sessions)), (1, 3), "{roots:?}");
    }
    std::fs::remove_dir_all(&base).unwrap();
  }

  #[test]
  fn merges_assistant_lines_and_reads_usage() {
    let line = |s: &str| serde_json::from_str::<Obj<Line>>(s).unwrap().0.unwrap();
    let mut session = Session::new("s", true, "/repo", Provider::Claude);
    let (mut calls, mut turns) = (vec![], HashMap::new());
    let lines = [
      r#"{"type": "assistant", "requestId": "r", "timestamp": "2026-01-01T00:00:00Z", "message": {"id": "m", "model": "x", "usage": {"input_tokens": 1, "cache_creation_input_tokens": 9, "output_tokens": 1}}}"#,
      r#"{"type": "assistant", "requestId": "r", "isSidechain": true, "message": {"id": "m", "model": "y", "usage": {"input_tokens": 1, "output_tokens": 5, "speed": "fast", "cache_creation": {"ephemeral_1h_input_tokens": 4}, "iterations": [{"type": "advisor_message", "output_tokens": 10}, {"type": "other", "output_tokens": 100}]}}}"#,
      r#"{"type": "assistant", "uuid": "u", "message": {"usage": {"input_tokens": true, "output_tokens": 2.0}}}"#,
    ];
    for x in lines {
      record_assistant(&mut session, &mut calls, &mut turns, &line(x));
    }

    assert_eq!(session.events.len(), 2);
    let e = &session.events[0];
    assert_eq!((e.model.as_deref(), e.speed, e.sidechain), (Some("x"), Some(Speed::Fast), true));
    assert_eq!(e.identity, Some(("m".to_string(), Some("r".to_string()))));
    let usage = Usage { input: 1, cache_write_1h: 4, output: 15, ..Default::default() };
    assert_eq!(e.usage, Some(usage));
    assert_eq!(session.events[1].usage, Some(Usage::default()));
    assert_eq!(session.events[1].identity, None);

    let max = u64::MAX;
    let raw = format!(
      r#"{{"cache_creation": {{"ephemeral_5m_input_tokens": {max}, "ephemeral_1h_input_tokens": 1}}}}"#
    );
    let usage = serde_json::from_str::<RawUsage>(&raw).unwrap().usage();
    assert_eq!((usage.cache_write_5m, usage.cache_write_1h), (max, 1));
  }

  #[test]
  fn reads_the_effort_of_a_turn() {
    let line = |s: &str| serde_json::from_str::<Obj<Line>>(s).unwrap().0.unwrap();
    let mut session = Session::new("s", true, "/repo", Provider::Claude);
    let (mut calls, mut turns) = (vec![], HashMap::new());
    let lines = [
      r#"{"type": "assistant", "effort": "high", "perTurnEffort": "max", "message": {"id": "a", "usage": {"input_tokens": 1}}}"#,
      r#"{"type": "assistant", "effort": "low", "message": {"id": "b", "usage": {"input_tokens": 1}}}"#,
      r#"{"type": "assistant", "message": {"id": "c", "usage": {"input_tokens": 1}}}"#,
    ];
    for x in lines {
      record_assistant(&mut session, &mut calls, &mut turns, &line(x));
    }
    let effort: Vec<_> = session.events.iter().map(|x| x.effort.as_deref()).collect();
    assert_eq!(effort, [Some("max"), Some("low"), None]);
  }
}
