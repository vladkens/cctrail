// Copyright (c) vladkens | MIT License | https://github.com/vladkens/cctrail

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::Path;

use crate::model::{Provider, Session, Ts};

/// Folds agent worktrees into their repository by path alone, so it works for deleted ones too,
/// and clones of a repository (directories of the same name) into the one used last.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Folds {
  /// The Codex and Claude homes (`same_path`): their `worktrees` name no repository.
  homes: Vec<String>,
  /// A worktree-folded directory (`same_path`) → the clone it folds into, or its own shown
  /// spelling.
  clones: HashMap<String, String>,
}

impl Folds {
  pub fn new(homes: &[String]) -> Self {
    Self { homes: homes.iter().map(|x| same_path(x)).collect(), clones: HashMap::new() }
  }

  /// The repository directory a directory belongs to: its worktree's repository, then the clone
  /// that repository folds into.
  pub fn fold(&self, dir: &str) -> String {
    let repo = self.worktree(&repo(dir));
    self.clones.get(&same_path(&repo)).cloned().unwrap_or(repo)
  }

  /// The repository a directory belongs to: `<repo>` for `<repo>/.<tool>/worktrees/<name>`,
  /// `<repo>/.worktrees/<name>` and `<repo>-worktrees/<name>` (and below them); else itself.
  fn worktree(&self, dir: &str) -> String {
    let is_sep = |c: char| c == '/' || c == '\\';
    let mut segs = vec![];
    let mut start = 0;
    for (i, c) in dir.char_indices().filter(|x| is_sep(x.1)) {
      segs.push((start, i));
      start = i + c.len_utf8();
    }
    segs.push((start, dir.len()));

    // The text before segment `k`, without its separator; a worktree needs a name after it.
    let before = |k: usize| &dir[..segs[k].0.saturating_sub(1)];
    let has_name = |x: &str| x.split(is_sep).any(|x| !x.is_empty());
    for (k, &(s, e)) in segs.iter().enumerate().skip(1) {
      if segs.get(k + 1).is_none_or(|x| x.1 == x.0) {
        continue;
      }
      let prev = &dir[segs[k - 1].0..segs[k - 1].1];
      let repo = match &dir[s..e] {
        ".worktrees" => before(k).to_string(),
        "worktrees" if prev.len() > 1 && prev.starts_with('.') => {
          if self.homes.contains(&same_path(&dir[..segs[k - 1].1])) {
            continue;
          }
          before(k - 1).to_string()
        }
        name => match name.strip_suffix("-worktrees") {
          Some(stem) if !stem.is_empty() => dir[..s].to_string() + stem,
          _ => continue,
        },
      };
      if has_name(&repo) {
        return repo;
      }
    }
    dir.to_string()
  }
}

/// Folds every session's directory into its repository, keeping the logged one in `cwd`.
pub fn fold_sessions(sessions: &mut [Session]) -> Folds {
  let mut folds = Folds::new(&homes());
  // Sessions share a few hundred directories: fold each directory once.
  let known: HashMap<String, String> =
    sessions.iter().filter_map(|x| Some((x.workdir.clone(), x.repo.clone()?))).collect();
  let mut cache: HashMap<String, String> = HashMap::new();
  for x in sessions.iter_mut() {
    x.cwd = x.workdir.clone();
    let fold = || match repository(&x.cwd) {
      Some(_) => folds.worktree(&repo(&x.cwd)),
      None => folds.worktree(known.get(&x.cwd).unwrap_or(&x.cwd)),
    };
    x.workdir = cache.entry(x.cwd.clone()).or_insert_with(fold).clone();
  }

  adopt_scratchpads(sessions);

  // One entry per directory however it was spelled (`same_path`), shown as its latest spelling.
  let mut seen: HashMap<String, Dir> = HashMap::new();
  for x in sessions.iter() {
    let last = x.events.iter().filter_map(|e| e.ts).max();
    let dir = seen.entry(same_path(&x.workdir)).or_insert_with(|| Dir {
      path: x.workdir.clone(),
      last: None,
      remotes: BTreeSet::new(),
    });
    if last > dir.last {
      (dir.path, dir.last) = (x.workdir.clone(), last);
    }
    dir.remotes.extend(x.remote.clone());
  }
  let dirs: Vec<Dir> = seen.into_values().collect();
  folds.clones = clones(&dirs, &temp_dirs());
  // Every spelling of a directory that folds nowhere still takes its one shown spelling.
  for x in &dirs {
    folds.clones.entry(same_path(&x.path)).or_insert_with(|| x.path.clone());
  }
  for x in sessions.iter_mut() {
    if let Some(clone) = folds.clones.get(&same_path(&x.workdir)) {
      x.workdir = clone.clone();
    }
  }
  folds
}

/// The repository a directory is in, a gone one itself: a session's `cd src` stays in it.
fn repo(dir: &str) -> String {
  match repository(dir) {
    Some(x) if x != Path::new(dir) => x.to_string_lossy().to_string(),
    _ => dir.to_string(),
  }
}

/// The nearest directory up with a `.git` on disk, below the home, which may be in git too.
pub fn repository(dir: &str) -> Option<&Path> {
  let path = Path::new(dir);
  let home = crate::config::home_dir();
  for x in path.ancestors().filter(|_| path.is_absolute()) {
    if x.parent().is_none() || home.as_ref().is_some_and(|h| h.starts_with(x)) {
      break;
    }

    if x.join(".git").exists() {
      return Some(x);
    }
  }

  None
}

/// A session run in a Claude Code scratchpad (`claude -p`, `codex exec` an agent started there)
/// takes the directories of the session owning it, where that one was when it started.
fn adopt_scratchpads(sessions: &mut [Session]) {
  let first = |x: &Session| x.events.iter().filter_map(|e| e.ts).min();
  let owned: Vec<(usize, String, Option<Ts>)> = sessions
    .iter()
    .enumerate()
    .filter_map(|(i, x)| Some((i, scratchpad_owner(&x.cwd)?.to_string(), first(x))))
    .collect();
  let owners: HashSet<&str> = owned.iter().map(|x| x.1.as_str()).collect();

  // Each owner's sessions by their events, in time order.
  let mut times: HashMap<&str, Vec<(Ts, usize)>> = HashMap::new();
  for (i, x) in sessions.iter().enumerate() {
    let owner = x.provider == Provider::Claude && owners.contains(x.root_id.as_str());
    if owner && scratchpad_owner(&x.cwd).is_none() {
      let stamps = x.events.iter().filter_map(|e| e.ts).map(|ts| (ts, i));
      times.entry(&x.root_id).or_default().extend(stamps);
    }
  }

  times.values_mut().for_each(|x| x.sort_unstable());
  // An owner that worked only in a scratchpad itself passes on to its own owner.
  let next: HashMap<&str, &str> = owned
    .iter()
    .map(|x| (sessions[x.0].root_id.as_str(), x.1.as_str()))
    .filter(|x| x.0 != x.1)
    .collect();
  let mut moves = vec![];
  for (i, owner, at) in &owned {
    let up = std::iter::successors(Some(owner.as_str()), |x| next.get(x).copied());
    // Bounded, as crafted logs can own each other.
    let Some(times) = up.take(owned.len() + 1).find_map(|x| times.get(x).filter(|x| !x.is_empty()))
    else {
      continue;
    };
    let before = times.partition_point(|x| at.is_some_and(|at| x.0 <= at));
    let j = times[before.saturating_sub(1)].1;
    moves.push((*i, sessions[j].workdir.clone(), sessions[j].cwd.clone()));
  }

  for (i, workdir, cwd) in moves {
    (sessions[i].workdir, sessions[i].cwd) = (workdir, cwd);
  }
}

/// The session id in a Claude Code scratchpad's path: `<tmp>/claude-<uid>/<project>/<session>/…`.
fn scratchpad_owner(dir: &str) -> Option<&str> {
  let mut segs = dir.split(['/', '\\']);
  let uid = |x: &str| x.strip_prefix("claude-").is_some_and(|x| x.parse::<u32>().is_ok());
  segs.find(|x| uid(x))?;
  segs.next()?;
  segs.next().filter(|x| x.len() == 36 && x.split('-').map(str::len).eq([8, 4, 4, 4, 12]))
}

/// A repository directory as the sessions saw it.
struct Dir {
  path: String,
  /// The latest activity in it.
  last: Option<Ts>,
  /// Every git remote Codex logged for it.
  remotes: BTreeSet<String>,
}

/// Clones of one repository: directories of the same name fold into the one with the latest
/// activity. A temp directory, a directory holding other session directories (`~/Code`) and
/// directories Codex saw only with different git remotes never fold together. Keys are `same_path`.
fn clones(dirs: &[Dir], temps: &[String]) -> HashMap<String, String> {
  let keys: Vec<String> = dirs.iter().map(|x| same_path(&x.path)).collect();
  let below =
    |dir: &str, root: &str| dir.len() > root.len() + 1 && dir.starts_with(&format!("{root}/"));
  let mut groups: HashMap<&str, Vec<&Dir>> = HashMap::new();
  for (x, key) in dirs.iter().zip(&keys) {
    let Some((_, name)) = key.rsplit_once('/').filter(|x| !x.1.is_empty()) else { continue };
    let temp = temps.iter().any(|t| key == t || below(key, t));
    if temp || keys.iter().any(|other| below(other, key)) {
      continue;
    }
    groups.entry(name).or_default().push(x);
  }

  let mut map = HashMap::new();
  for mut group in groups.into_values() {
    // The latest first; ties by path, so the result doesn't depend on the order of sessions.
    group.sort_by(|a, b| b.last.cmp(&a.last).then_with(|| a.path.cmp(&b.path)));
    let mut repos: Vec<(&str, BTreeSet<String>)> = vec![];
    for x in group {
      // Unknown remotes match anything; known ones must share at least one.
      let fits =
        |r: &BTreeSet<String>| r.is_empty() || x.remotes.is_empty() || !r.is_disjoint(&x.remotes);
      match repos.iter_mut().find(|r| fits(&r.1)) {
        Some(repo) => {
          repo.1.extend(x.remotes.iter().cloned());
          if repo.0 != x.path {
            map.insert(same_path(&x.path), repo.0.to_string());
          }
        }
        None => repos.push((&x.path, x.remotes.clone())),
      }
    }
  }
  map
}

/// System temp directories (`same_path`): sessions there are throwaway, never a clone.
fn temp_dirs() -> Vec<String> {
  let fixed = ["/tmp", "/var/tmp", "/var/folders"].map(String::from);
  // macOS keeps them under /private too.
  let fixed = fixed.iter().flat_map(|x| [x.clone(), format!("/private{x}")]).collect::<Vec<_>>();
  let env = ["TMPDIR", "TEMP", "TMP"].into_iter().filter_map(std::env::var_os);
  let env = env.map(|x| x.to_string_lossy().to_string()).filter(|x| !x.is_empty());
  fixed.into_iter().chain(env).map(|x| same_path(&x)).collect()
}

/// `host/owner/repo` of a git remote URL: scheme, user, port, `git@host:` and `.git` dropped, the
/// host lowercased. None for a local path or anything else without a host.
pub fn normalize_remote(url: &str) -> Option<String> {
  let url = url.trim();
  let (host, path) = match url.split_once("://") {
    Some((scheme, _)) if scheme.eq_ignore_ascii_case("file") => return None,
    Some((_, rest)) => {
      let (authority, path) = rest.split_once('/')?;
      let host = authority.rsplit_once('@').map_or(authority, |x| x.1);
      // A bracketed IPv6 host keeps its colons; otherwise `:` starts the port.
      let host = match host.strip_prefix('[').and_then(|x| x.split_once(']')) {
        Some((ip, _)) => &host[..ip.len() + 2],
        None => host.split_once(':').map_or(host, |x| x.0),
      };
      (host, path)
    }
    // scp-like `user@host:owner/repo`; one letter before `:` is a Windows drive.
    None => {
      let (authority, path) = url.split_once(':')?;
      if authority.contains('/') || authority.len() < 2 {
        return None;
      }
      (authority.rsplit_once('@').map_or(authority, |x| x.1), path)
    }
  };
  let path = path.trim_matches('/');
  let path = path.strip_suffix(".git").unwrap_or(path).trim_end_matches('/');
  match host.is_empty() || path.is_empty() {
    true => None,
    false => Some(format!("{}/{path}", host.to_lowercase())),
  }
}

/// The Codex and Claude homes, the configured and the default ones.
fn homes() -> Vec<String> {
  let home = crate::config::home_dir();
  let roots = [
    crate::parser::history_roots("CODEX_HOME", ".codex"),
    crate::parser::history_roots("CLAUDE_CONFIG_DIR", ".claude"),
  ];
  let defaults = [".codex", ".claude"].into_iter().filter_map(|x| Some(home.as_ref()?.join(x)));
  // Logged directories are absolute and resolved: a relative override (`CODEX_HOME=./.codex`) or a
  // profile linked elsewhere is compared by both its absolute and its real path.
  let both = |x: std::path::PathBuf| {
    let real = std::fs::canonicalize(&x).ok();
    [Some(std::path::absolute(&x).unwrap_or(x)), real].into_iter().flatten()
  };
  let homes = roots.into_iter().flatten().chain(defaults).flat_map(both);
  homes.map(|x| x.to_string_lossy().to_string()).collect()
}

/// A path for comparing, without a trailing separator; on Windows with `/` separators and
/// lowercase, as paths compare there.
fn same_path(path: &str) -> String {
  match cfg!(windows) {
    true => path.replace('\\', "/").trim_end_matches('/').to_lowercase(),
    false => path.trim_end_matches('/').to_string(),
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  #[test]
  fn folds_worktrees_by_path() {
    let folds = Folds::new(&["/home/me/.codex".into(), "/home/me/.claude/".into()]);
    let cases = [
      ("/home/me/Code/app/.claude/worktrees/tui", "/home/me/Code/app"),
      ("/home/me/Code/app/.claude/worktrees/tui/src/ui", "/home/me/Code/app"),
      ("/home/me/Code/df/.ralphex/worktrees/market", "/home/me/Code/df"),
      ("/home/me/Code/lalo/.worktrees/natui", "/home/me/Code/lalo"),
      ("/home/me/Code/lalo-worktrees/natui", "/home/me/Code/lalo"),
      ("C:\\Code\\lalo\\.worktrees\\natui", "C:\\Code\\lalo"),
      // The harness homes' own worktrees name no repository.
      ("/home/me/.codex/worktrees/a1b2/app", "/home/me/.codex/worktrees/a1b2/app"),
      ("/home/me/.claude/worktrees/x", "/home/me/.claude/worktrees/x"),
      // No worktree name, no dot directory, no repository name.
      ("/home/me/Code/lalo/.worktrees", "/home/me/Code/lalo/.worktrees"),
      ("/home/me/Code/lalo-worktrees", "/home/me/Code/lalo-worktrees"),
      ("/home/me/Code/worktrees/x", "/home/me/Code/worktrees/x"),
      ("/home/me/Code/-worktrees/x", "/home/me/Code/-worktrees/x"),
      ("/.worktrees/x", "/.worktrees/x"),
      ("/home/me/Code/app", "/home/me/Code/app"),
      ("unknown", "unknown"),
    ];
    for (dir, repo) in cases {
      assert_eq!(folds.fold(dir), repo, "{dir}");
    }
  }

  #[test]
  fn folds_directories_into_their_repository_on_disk() {
    let dir = std::env::temp_dir().join(format!("cctrail-repos-{}", std::process::id()));
    for x in ["app/.git", "app/src/ui", "app/3rd/lib/.git", "app/.worktrees/a/src", "plain/x"] {
      std::fs::create_dir_all(dir.join(x)).unwrap();
    }

    std::fs::write(dir.join("app/.worktrees/a/.git"), "gitdir: ../../.git/worktrees/a").unwrap();
    let path = |x: &str| dir.join(x).to_string_lossy().to_string();
    let folds = Folds::new(&[]);
    let cases = [
      ("app", "app"),
      ("app/src/ui", "app"),
      // A repository inside another one is its own.
      ("app/3rd/lib", "app/3rd/lib"),
      ("app/.worktrees/a/src", "app"),
      // Outside a repository, or gone: the directory.
      ("plain/x", "plain/x"),
      ("gone/src", "gone/src"),
    ];
    for (x, expected) in cases {
      assert_eq!(folds.fold(&path(x)), path(expected), "{x}");
    }

    std::fs::remove_dir_all(&dir).unwrap();
  }

  #[test]
  fn reads_the_owner_of_a_scratchpad() {
    let id = "05d04dcd-2560-4e52-bcf9-c2eb8598f0c5";
    let cases = [
      (format!("/private/tmp/claude-501/-Users-me-Code/{id}/scratchpad/x"), Some(id)),
      (format!("/tmp/claude-1000/-home-me/{id}"), Some(id)),
      (format!("/tmp/claude-me/-home-me/{id}/scratchpad"), None),
      ("/tmp/claude-501/-home-me/not-a-session/scratchpad".into(), None),
      (format!("/home/me/Code/{id}"), None),
    ];
    for (dir, owner) in &cases {
      assert_eq!(scratchpad_owner(dir), *owner, "{dir}");
    }
  }

  #[test]
  fn folds_scratchpad_sessions_into_their_owner() {
    let owner = "05d04dcd-2560-4e52-bcf9-c2eb8598f0c5";
    let pad = format!("/tmp/claude-501/-code/{owner}/scratchpad");
    let session = |id: &str, dir: &str, provider, ts: Ts| {
      let mut x = Session::new(id, true, dir, provider);
      x.events.push(crate::model::Event::activity(ts));
      x
    };
    let mut sessions = [
      // The owner moved from `app` to `web`, and once into its own scratchpad.
      session(owner, "/code/app", Provider::Claude, 10),
      session(owner, "/code/web", Provider::Claude, 100),
      session(owner, &pad, Provider::Claude, 120),
      // Runs it started there, before, between and after its moves.
      session("a", &format!("{pad}/x"), Provider::Codex, 5),
      session("b", &format!("{pad}/y"), Provider::Claude, 50),
      session("c", &pad, Provider::Codex, 150),
      // A scratchpad of a session that isn't in the history.
      session(
        "d",
        "/tmp/claude-501/-code/11111111-2222-3333-4444-555555555555",
        Provider::Codex,
        50,
      ),
    ];
    fold_sessions(&mut sessions);
    let dirs: Vec<&str> = sessions.iter().map(|x| x.workdir.as_str()).collect();
    let expected = ["/code/app", "/code/web", "/code/web", "/code/app", "/code/app", "/code/web"];
    assert_eq!(dirs[..6], expected);
    assert_eq!(dirs[6], "/tmp/claude-501/-code/11111111-2222-3333-4444-555555555555");
    assert_eq!(sessions[4].cwd, "/code/app");
  }

  #[test]
  fn folds_a_scratchpad_run_of_a_scratchpad_run() {
    let [a, b, c] = ["1", "2", "3"]
      .map(|x| format!("{0}-{1}-{1}-{1}-{2}", x.repeat(8), x.repeat(4), x.repeat(12)));
    let pad = |x: &str| format!("/tmp/claude-501/-code/{x}/scratchpad");
    let session = |id: &str, dir: &str, ts: Ts| {
      let mut x = Session::new(id, true, dir, Provider::Claude);
      x.events.push(crate::model::Event::activity(ts));
      x
    };
    let mut sessions =
      [session(&a, "/code/app", 1), session(&b, &pad(&a), 2), session(&c, &pad(&b), 3)];
    fold_sessions(&mut sessions);
    assert!(sessions.iter().all(|x| x.workdir == "/code/app"));

    // Two that own each other have no project.
    let mut sessions = [session(&a, &pad(&b), 1), session(&b, &pad(&a), 2)];
    fold_sessions(&mut sessions);
    assert_eq!(sessions[0].cwd, pad(&b));

    // An owner whose times didn't parse tells no project.
    let mut sessions = [session(&a, "/code/app", 1), session(&b, &pad(&a), 2)];
    sessions[0].events[0].ts = None;
    fold_sessions(&mut sessions);
    assert_eq!(sessions[1].cwd, pad(&a));
  }

  #[test]
  fn compares_homes_as_paths() {
    let folds = Folds::new(&["C:/Users/Me/.codex/".into()]);
    let dir = "C:\\Users\\me\\.codex\\worktrees\\a1\\repo";
    // Windows compares with either separator and any case: the home's own worktree stays.
    let expected = if cfg!(windows) { dir } else { "C:\\Users\\me" };
    assert_eq!(folds.fold(dir), expected);
    let dir = "C:/Users/Me/.codex/worktrees/a1/repo";
    assert_eq!(folds.fold(dir), dir);
  }

  fn dir(path: &str, last: Ts, remote: Option<&str>) -> Dir {
    Dir {
      path: path.into(),
      last: Some(last),
      remotes: remote.map(String::from).into_iter().collect(),
    }
  }

  #[test]
  fn folds_clones_by_name_into_the_latest() {
    let temps = ["/tmp".to_string()];
    let dirs = [
      dir("/h/Code/macmon", 30, None),
      dir("/h/Code/pub/macmon", 20, Some("github.com/me/macmon")),
      dir("/Volumes/Data/h/Code/pub/macmon", 10, None),
      dir("/h/Code/other", 5, None),
    ];
    let map = clones(&dirs, &temps);
    assert_eq!(
      map.get(&same_path("/h/Code/pub/macmon")).map(String::as_str),
      Some("/h/Code/macmon")
    );
    assert_eq!(
      map.get(&same_path("/Volumes/Data/h/Code/pub/macmon")).map(String::as_str),
      Some("/h/Code/macmon")
    );
    assert_eq!(map.len(), 2);
  }

  #[test]
  fn keeps_temp_parents_and_other_remotes_apart() {
    let temps = ["/tmp".to_string(), "/private/var/folders".to_string()];
    let dirs = [
      // Temp directories never fold, not even with a same-named repository.
      dir("/tmp/x/run-1", 10, None),
      dir("/private/var/folders/ab/T/run-1", 20, None),
      dir("/h/run-1", 5, None),
      // A directory holding other session directories is no clone.
      dir("/h/Code", 10, None),
      dir("/h/Code/app", 10, None),
      dir("/h/old/Code", 30, None),
      // Different remotes stay apart; one without a remote joins the latest.
      dir("/h/vpn", 30, Some("github.com/me/vpn")),
      dir("/h/priv/vpn", 20, Some("github.com/me/other-vpn")),
      dir("/h/old/vpn", 10, None),
    ];
    let map = clones(&dirs, &temps);
    assert_eq!(map.get(&same_path("/h/old/vpn")).map(String::as_str), Some("/h/vpn"));
    assert_eq!(map.len(), 1, "{map:?}");
  }

  #[test]
  fn folds_worktrees_then_clones() {
    let mut folds = Folds::new(&[]);
    folds.clones.insert("/a/app".into(), "/b/app".into());
    assert_eq!(folds.fold("/a/app/.worktrees/x"), "/b/app");
    assert_eq!(folds.fold("/a/app"), "/b/app");
    assert_eq!(folds.fold("/c/app"), "/c/app");
  }

  #[test]
  fn normalizes_remotes() {
    let repo = Some("github.com/vladkens/macmon".to_string());
    for url in [
      "git@github.com:vladkens/macmon.git",
      "https://github.com/vladkens/macmon",
      "https://user:token@GitHub.com/vladkens/macmon.git/",
      "ssh://git@github.com:22/vladkens/macmon.git",
    ] {
      assert_eq!(normalize_remote(url), repo, "{url}");
    }
    for url in ["", "/srv/git/repo.git", "file:///srv/repo.git", "C:\\repo", "https://host"] {
      assert_eq!(normalize_remote(url), None, "{url}");
    }
    let some = |x: &str| Some(x.to_string());
    assert_eq!(
      normalize_remote("ssh://git@[2001:db8::1]:22/team/app.git"),
      some("[2001:db8::1]/team/app")
    );
    assert_ne!(
      normalize_remote("ssh://git@[2001:db8::1]/team/app.git"),
      normalize_remote("ssh://git@[2001:db8::2]/team/app.git")
    );
    assert_eq!(normalize_remote("git@host:/srv/git/app.git"), some("host/srv/git/app"));
  }

  #[test]
  fn folds_clones_sharing_any_remote() {
    let dir = |path: &str, last: Ts, remotes: &[&str]| Dir {
      path: path.into(),
      last: Some(last),
      remotes: remotes.iter().map(|x| x.to_string()).collect(),
    };
    // /a/app saw remotes A and B, /b/app only A: one repository whichever order.
    let dirs = [dir("/a/app", 2, &["B", "A"]), dir("/b/app", 1, &["A"]), dir("/c/app", 0, &["C"])];
    let map = clones(&dirs, &[]);
    assert_eq!(map.get(&same_path("/b/app")).map(String::as_str), Some("/a/app"));
    assert_eq!(map.get(&same_path("/c/app")), None);
  }

  #[test]
  fn folds_sessions_keeping_the_logged_directory() {
    let mut sessions =
      [Session::new("s", true, "/repo/.worktrees/a", crate::model::Provider::Claude)];
    fold_sessions(&mut sessions);
    let x = &sessions[0];
    assert_eq!((x.workdir.as_str(), x.cwd.as_str()), ("/repo", "/repo/.worktrees/a"));
  }
}
