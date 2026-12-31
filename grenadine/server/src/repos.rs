//! The configured repositories: local clones of GitHub repositories, kept
//! in the database and changed from the Settings dialog while the server
//! runs.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use anyhow::{Context, Result, bail};
use grenadine_core::api::{CloneInfo, ServerEvent};
use tokio::sync::Mutex;

use crate::db::Db;
use crate::git::Repo;
use crate::sync::{ClonedRepo, State};
use crate::{agent, api, auto_review};

/// A repository in the saved list.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedRepo {
    /// `owner/name` on GitHub.
    pub slug: String,
    pub path: String,
    pub remote: String,
}

struct Entry {
    path: String,
    remote: String,
    /// The clone, or why it can't be used. One that can't doesn't count as
    /// configured; it's only listed in the settings.
    clone: Result<Arc<ClonedRepo>, String>,
}

/// The saved repositories by `owner/name`. Whoever looks a clone up keeps
/// it for as long as its work takes, also after it's removed here.
pub struct Repos {
    /// Authenticates the clones' fetches.
    token: String,
    entries: RwLock<BTreeMap<String, Entry>>,
}

/// Splits `PATH[:REMOTE]`; the remote is `origin` by default.
fn parse_spec(spec: &str) -> (&str, &str) {
    // Only split off a remote when what follows the last colon looks
    // like one, so paths with colons still work.
    match spec.rsplit_once(':') {
        Some((p, r)) if !r.is_empty() && !r.contains('/') => (p, r),
        _ => (spec, "origin"),
    }
}

/// The path typed into a page, which has no current directory it could be
/// relative to. `~` is `home`.
fn typed_path(path: &str, home: Option<&Path>) -> Result<PathBuf> {
    let expanded = match (path.strip_prefix('~'), home) {
        (Some(""), Some(home)) => home.to_owned(),
        (Some(rest), Some(home)) if rest.starts_with('/') => {
            home.join(rest.trim_start_matches('/'))
        }
        _ => PathBuf::from(path),
    };
    if !expanded.is_absolute() {
        bail!("give the clone's full path, starting with / or ~/");
    }
    Ok(expanded)
}

fn open(path: &Path, remote: &str, token: &str) -> Result<(SavedRepo, Arc<ClonedRepo>)> {
    let repo = Repo::open(path, remote)?.with_token(token);
    let saved = SavedRepo {
        slug: repo.slug.clone(),
        path: repo
            .path
            .to_str()
            .context("the clone's path isn't UTF-8")?
            .to_owned(),
        remote: remote.to_owned(),
    };
    let cloned = Arc::new(ClonedRepo {
        repo,
        git_lock: Mutex::new(()),
    });
    Ok((saved, cloned))
}

/// Opens a clone from the saved list, which must still be of the
/// repository it was saved as.
fn reopen(saved: &SavedRepo, token: &str) -> Result<Arc<ClonedRepo>> {
    let (now, cloned) = open(Path::new(&saved.path), &saved.remote, token)?;
    if now.slug != saved.slug {
        bail!(
            "its remote {} is {} now; remove this and add the clone again",
            saved.remote,
            now.slug
        );
    }
    Ok(cloned)
}

impl Repos {
    /// Adds the clones in `specs`, from the command line, to the saved list
    /// and opens all of it. A clone in `specs` that doesn't open is an
    /// error; a saved one is only marked as broken, so that a clone that
    /// moved doesn't keep the server from starting.
    pub fn load(db: &Db, specs: &[String], token: &str) -> Result<Repos> {
        let mut given = BTreeMap::new();
        for spec in specs {
            let (path, remote) = parse_spec(spec);
            let (saved, cloned) = open(path.as_ref(), remote, token)?;
            if given.contains_key(&saved.slug) {
                bail!("{} is configured twice", saved.slug);
            }
            given.insert(saved.slug.clone(), (saved, cloned));
        }
        // Only once all of them opened.
        for (saved, _) in given.values() {
            db.save_repo(saved)?;
        }
        let mut entries = BTreeMap::new();
        for saved in db.saved_repos()? {
            let clone = match given.remove(&saved.slug) {
                Some((_, cloned)) => Ok(cloned),
                None => reopen(&saved, token).map_err(|e| format!("{e:#}")),
            };
            match &clone {
                Ok(_) => tracing::info!("{} is {}", saved.path, saved.slug),
                Err(e) => tracing::warn!("can't use {}: {e}", saved.slug),
            }
            entries.insert(
                saved.slug,
                Entry {
                    path: saved.path,
                    remote: saved.remote,
                    clone,
                },
            );
        }
        Ok(Repos {
            token: token.to_owned(),
            entries: RwLock::new(entries),
        })
    }

    pub fn get(&self, slug: &str) -> Option<Arc<ClonedRepo>> {
        let entries = self.entries.read().unwrap();
        entries.get(slug)?.clone.as_ref().ok().cloned()
    }

    pub fn contains(&self, slug: &str) -> bool {
        self.get(slug).is_some()
    }

    /// The configured clones by `owner/name`, as they are now.
    pub fn all(&self) -> BTreeMap<String, Arc<ClonedRepo>> {
        let entries = self.entries.read().unwrap();
        entries
            .iter()
            .filter_map(|(slug, e)| Some((slug.clone(), e.clone.as_ref().ok()?.clone())))
            .collect()
    }

    /// The configured repositories' `owner/name`s, sorted.
    pub fn slugs(&self) -> Vec<String> {
        self.all().into_keys().collect()
    }
}

#[cfg(test)]
impl From<BTreeMap<String, Arc<ClonedRepo>>> for Repos {
    fn from(clones: BTreeMap<String, Arc<ClonedRepo>>) -> Repos {
        let entries = clones
            .into_iter()
            .map(|(slug, cloned)| {
                let entry = Entry {
                    path: cloned.repo.path.display().to_string(),
                    remote: "origin".into(),
                    clone: Ok(cloned),
                };
                (slug, entry)
            })
            .collect();
        Repos {
            token: "dummy".into(),
            entries: RwLock::new(entries),
        }
    }
}

/// The saved repositories, for the settings.
pub fn list(state: &State) -> Result<Vec<CloneInfo>> {
    let sessions = state.db.sessions_by_repo()?;
    let entries = state.repos.entries.read().unwrap();
    Ok(entries
        .iter()
        .map(|(slug, e)| CloneInfo {
            repo: slug.clone(),
            path: e.path.clone(),
            remote: e.remote.clone(),
            error: e.clone.as_ref().err().cloned(),
            sessions: sessions.get(slug).copied().unwrap_or(0),
        })
        .collect())
}

/// Adds the clone that `spec`, a `PATH[:REMOTE]` typed into a page, names,
/// and returns its `owner/name`. Adding one that's listed as broken again
/// replaces it.
pub async fn add(state: &Arc<State>, spec: &str) -> Result<String> {
    let (path, remote) = parse_spec(spec.trim());
    let home = std::env::var_os("HOME").map(PathBuf::from);
    let path = typed_path(path, home.as_deref())?;
    let (remote, token) = (remote.to_owned(), state.repos.token.clone());
    let (saved, cloned) =
        tokio::task::spawn_blocking(move || open(&path, &remote, &token)).await??;
    {
        let mut entries = state.repos.entries.write().unwrap();
        if let Some(e) = entries.get(&saved.slug)
            && e.clone.is_ok()
        {
            bail!("{} is already in the list, at {}", saved.slug, e.path);
        }
        // Before a poll can see the repository, or its open PRs would get
        // reviewed.
        auto_review::start_watching(&state.db, [&saved.slug], agent::now())?;
        state.db.save_repo(&saved)?;
        entries.insert(
            saved.slug.clone(),
            Entry {
                path: saved.path.clone(),
                remote: saved.remote,
                clone: Ok(cloned),
            },
        );
    }
    tracing::info!("added {}, which is {}", saved.path, saved.slug);
    changed(state);
    Ok(saved.slug)
}

/// How removing a repository went.
#[derive(Debug, PartialEq, Eq)]
pub enum Removed {
    Yes,
    NotListed,
    /// It wasn't, because of the work in it that this describes.
    Busy(String),
}

/// Takes the repository off the list, unless something is running in it.
/// Its clone, sessions, settings and synced PRs stay, for when it's added
/// again.
pub fn remove(state: &Arc<State>, slug: &str) -> Result<Removed> {
    {
        let mut entries = state.repos.entries.write().unwrap();
        if !entries.contains_key(slug) {
            return Ok(Removed::NotListed);
        }
        let mut busy: Vec<String> = agent::busy_sessions_in(state, slug)
            .into_iter()
            .map(|s| if s.title.is_empty() { s.id } else { s.title })
            .map(|title| format!("“{title}”"))
            .collect();
        busy.extend(
            api::busy_merges(state)
                .into_iter()
                .filter(|key| key.repo == slug)
                .map(|key| format!("the merge of #{}", key.number)),
        );
        if !busy.is_empty() {
            return Ok(Removed::Busy(format!(
                "{slug} is busy. Wait for these to finish, or stop them: {}",
                busy.join(", ")
            )));
        }
        state.db.remove_repo(slug, agent::now())?;
        entries.remove(slug);
    }
    tracing::info!("removed {slug}");
    changed(state);
    state.send(ServerEvent::AutoReviewsChanged);
    Ok(Removed::Yes)
}

/// Tells the pages about a change to the list and searches the inboxes
/// again.
fn changed(state: &State) {
    state.send(ServerEvent::ReposChanged);
    state.send(ServerEvent::InboxesChanged);
    state.inbox_searches.lock().unwrap().request_all();
    state.poke.notify_one();
}

/// The arguments a restart runs the new version with: `args` without the
/// `--repo`s. They're in the saved list, and passing them again would bring
/// back the ones that were removed since.
pub fn restart_args(args: impl IntoIterator<Item = OsString>) -> Vec<OsString> {
    let mut kept = Vec::new();
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == "--repo" {
            args.next();
        } else if !arg.as_encoded_bytes().starts_with(b"--repo=") {
            kept.push(arg);
        }
    }
    kept
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::PrKey;

    use super::*;
    use crate::git::tests::{Fixture, fixture};

    fn spec(fx: &Fixture) -> String {
        fx.clone.path.display().to_string()
    }

    fn loaded(db: &Db, specs: &[String]) -> Repos {
        Repos::load(db, specs, "dummy").unwrap()
    }

    #[test]
    fn specs_name_a_path_and_maybe_a_remote() {
        assert_eq!(parse_spec("/a/b"), ("/a/b", "origin"));
        assert_eq!(parse_spec("/a/b:up"), ("/a/b", "up"));
        assert_eq!(parse_spec("/a:x/b"), ("/a:x/b", "origin"));
    }

    #[test]
    fn typed_paths_are_absolute_or_in_the_home() {
        let home = Some(Path::new("/home/me"));
        let path = |p| typed_path(p, home).ok();
        assert_eq!(path("/a/b"), Some("/a/b".into()));
        assert_eq!(path("~/a"), Some("/home/me/a".into()));
        assert_eq!(path("~"), Some("/home/me".into()));
        assert_eq!(path("a/b"), None);
        assert_eq!(path("~other/a"), None);
        assert_eq!(path(""), None);
        assert!(typed_path("~/a", None).is_err());
    }

    #[test]
    fn a_restart_drops_the_repos() {
        let args = ["--repo=/a", "--port=1", "--repo", "/b:up", "--bind", "::"];
        assert_eq!(
            restart_args(args.map(OsString::from)),
            ["--port=1", "--bind", "::"]
        );
    }

    #[test]
    fn flags_are_saved() {
        let fx = fixture();
        let db = Db::in_memory();
        assert!(loaded(&db, &[]).slugs().is_empty());
        let slug = fx.clone.slug.clone();
        assert_eq!(loaded(&db, &[spec(&fx)]).slugs(), [slug.as_str()]);
        // The next start needs no flag.
        assert_eq!(loaded(&db, &[]).slugs(), [slug.as_str()]);

        // A flag replaces what was saved for its repository.
        let moved = SavedRepo {
            slug: slug.clone(),
            path: "/nonexistent".into(),
            remote: "origin".into(),
        };
        db.save_repo(&moved).unwrap();
        assert_eq!(loaded(&db, &[spec(&fx)]).slugs(), [slug]);
        assert_eq!(db.saved_repos().unwrap()[0].path, spec(&fx));
    }

    #[test]
    fn bad_flags_fail_and_save_nothing() {
        let fx = fixture();
        let db = Db::in_memory();
        for specs in [[spec(&fx), "/nonexistent".into()], [spec(&fx), spec(&fx)]] {
            assert!(Repos::load(&db, &specs, "dummy").is_err());
        }
        assert!(db.saved_repos().unwrap().is_empty());
    }

    #[tokio::test]
    async fn broken_clones_are_listed_and_can_be_added_again() {
        let fx = fixture();
        let mut state = crate::sync::test_state();
        let broken = SavedRepo {
            slug: fx.clone.slug.clone(),
            path: "/nonexistent".into(),
            remote: "origin".into(),
        };
        let renamed = SavedRepo {
            slug: "old/name".into(),
            path: spec(&fx),
            remote: "origin".into(),
        };
        state.db.save_repo(&broken).unwrap();
        state.db.save_repo(&renamed).unwrap();
        let repos = loaded(&state.db, &[]);
        Arc::get_mut(&mut state).unwrap().repos = repos;
        assert!(state.repos.slugs().is_empty());
        assert!(!state.repos.contains(&broken.slug));
        let errors: BTreeMap<String, String> = list(&state)
            .unwrap()
            .into_iter()
            .map(|c| (c.repo, c.error.unwrap()))
            .collect();
        assert!(errors[&broken.slug].contains("no such directory"));
        assert!(errors["old/name"].contains(&broken.slug));

        add(&state, &spec(&fx)).await.unwrap();
        assert!(state.repos.contains(&broken.slug));
        assert_eq!(remove(&state, "old/name").unwrap(), Removed::Yes);
        assert_eq!(list(&state).unwrap().len(), 1);
    }

    #[tokio::test]
    async fn adds_and_removes() {
        let fx = fixture();
        let slug = fx.clone.slug.clone();
        let state = crate::sync::test_state();
        let mut events = state.events.subscribe();
        assert_eq!(
            add(&state, &format!(" {} ", spec(&fx))).await.unwrap(),
            slug
        );
        // The test state's channel only holds the last event.
        assert!(events.try_recv().is_err());
        assert!(matches!(events.try_recv(), Ok(ServerEvent::InboxesChanged)));
        assert!(state.repos.contains(&slug));
        assert_eq!(state.db.saved_repos().unwrap().len(), 1);
        assert!(state.inbox_searches.lock().unwrap().all);
        // PRs that are open already aren't reviewed.
        let settings = state.db.repo_settings(&slug).unwrap();
        assert!(settings.auto_review_since.is_some());

        for (spec, error) in [
            (spec(&fx), "already in the list"),
            ("/nonexistent".into(), "no such directory"),
            ("relative".into(), "full path"),
            (format!("{}:nope", spec(&fx)), "no remote named nope"),
        ] {
            let e = format!("{:#}", add(&state, &spec).await.unwrap_err());
            assert!(e.contains(error), "{e}");
        }

        assert_eq!(remove(&state, &slug).unwrap(), Removed::Yes);
        assert!(!state.repos.contains(&slug));
        assert!(state.db.saved_repos().unwrap().is_empty());
        assert_eq!(remove(&state, &slug).unwrap(), Removed::NotListed);
        // Its settings are still there when it's back.
        add(&state, &spec(&fx)).await.unwrap();
        assert_eq!(state.db.repo_settings(&slug).unwrap(), settings);
    }

    #[tokio::test]
    async fn busy_repositories_stay() {
        let fx = fixture();
        let slug = fx.clone.slug.clone();
        let state = crate::sync::test_state();
        add(&state, &spec(&fx)).await.unwrap();
        let key = |repo: &str| PrKey {
            repo: repo.to_owned(),
            number: 7,
        };
        // Another repository's merge doesn't matter.
        *state.starting_merges.lock().unwrap() = vec![key("o/other"), key(&slug)];
        let Removed::Busy(why) = remove(&state, &slug).unwrap() else {
            panic!("removed while a PR was merging");
        };
        assert!(why.contains("the merge of #7"), "{why}");
        assert!(state.repos.contains(&slug));
        state.starting_merges.lock().unwrap().pop();

        let session = agent::uuid();
        let row = agent::tests::session_row(&session, &slug, Path::new("/nonexistent"));
        state.db.create_agent(&row).unwrap();
        let busy = agent::busy_for_test(&state, &session);
        assert!(matches!(remove(&state, &slug).unwrap(), Removed::Busy(_)));
        assert_eq!(list(&state).unwrap()[0].sessions, 1);
        drop(busy);
        assert_eq!(remove(&state, &slug).unwrap(), Removed::Yes);
        assert!(state.db.agent(&session).unwrap().is_some());
    }
}
