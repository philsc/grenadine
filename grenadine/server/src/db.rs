//! The SQLite database: inboxes, the PRs they matched, each PR's versions
//! and review comments, and the agent sessions with their transcripts.

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::{Mutex, MutexGuard};

use anyhow::{Context, Result, bail};
use grenadine_core::api::{
    AgentBackend, AgentDot, AgentEvent, AgentEventKind, AgentPr, AgentPrs, AgentSession,
    AgentStatus, AutoReviewEntry, AutoReviewState, CiStatus, CleanupItem, CostUnit, GlobalSettings,
    Inbox, InboxEdit, Landed, Person, PrAgentDots, PrDetail, PrKey, PrSummary, RepoSettings,
    ReviewComment, ReviewDecision, ReviewInfo, SessionKind, SlashCommand, Stack, ThreadCounts,
    Version, VersionKind, leading_command,
};
use rusqlite::{Connection, OptionalExtension, params};

enum Migration {
    Sql(&'static str),
    /// Replaces every inbox with the defaults.
    ResetInboxes,
    /// Records the PRs that the sessions' transcripts show they opened, as
    /// open; the next poll looks up their states.
    BackfillAgentPrs,
    /// Adds `inboxes.sync_in_background` and sets it on the inboxes that
    /// still match a default that has it, name and filter, so that an
    /// edited default keeps it off. Reads DEFAULT_INBOXES so the names
    /// and filters aren't duplicated here.
    BackgroundDefaults,
    /// Counts the commands that the stored prompts, other than automatic
    /// reviews', started with into `skill_uses`.
    BackfillSkillUses,
    /// Moves what the sessions' `landed` says about their PRs to
    /// `agent_prs`, and gives sessions back the PRs that others took over.
    AssociatePrs,
}

/// Each entry upgrades the schema by one version.
const MIGRATIONS: &[Migration] = &[
    Migration::Sql(
        r#"
    CREATE TABLE inboxes (
        id INTEGER PRIMARY KEY,
        name TEXT NOT NULL,
        filter TEXT NOT NULL,
        position INTEGER NOT NULL,
        error TEXT
    );
    INSERT INTO inboxes (name, filter, position) VALUES
        ('Authored', 'is:open author:@me draft:false', 0),
        ('Drafts', 'is:open author:@me draft:true', 1),
        ('Review requested', 'is:open review-requested:@me draft:false', 2),
        ('Reviewed', 'is:open reviewed-by:@me draft:false', 3),
        ('Involved', 'is:open involves:@me draft:false', 4);

    -- The PRs an inbox's last search found, in GitHub's order.
    CREATE TABLE inbox_prs (
        inbox_id INTEGER NOT NULL REFERENCES inboxes(id) ON DELETE CASCADE,
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        rank INTEGER NOT NULL,
        PRIMARY KEY (inbox_id, repo, number)
    );

    CREATE TABLE prs (
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        title TEXT NOT NULL,
        body TEXT NOT NULL,
        author TEXT NOT NULL,
        state TEXT NOT NULL,
        is_draft INTEGER NOT NULL,
        url TEXT NOT NULL,
        created_at TEXT NOT NULL,
        updated_at TEXT NOT NULL,
        base_ref TEXT NOT NULL,
        head_ref TEXT NOT NULL,
        head_oid TEXT NOT NULL,
        approximate INTEGER NOT NULL DEFAULT 0,
        drift TEXT,
        sync_error TEXT,
        -- What updated_at and head_oid were at the last successful sync.
        synced_updated_at TEXT,
        synced_head_oid TEXT,
        PRIMARY KEY (repo, number)
    );

    CREATE TABLE versions (
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        idx INTEGER NOT NULL,
        sha TEXT NOT NULL,
        merge_base TEXT,
        kind TEXT NOT NULL,
        pushed_at TEXT,
        missing INTEGER NOT NULL,
        PRIMARY KEY (repo, number, idx)
    );

    CREATE TABLE comments (
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        id INTEGER NOT NULL,
        json TEXT NOT NULL,
        PRIMARY KEY (repo, number, id)
    );

    -- Every time recomputing a PR's versions gave a different answer.
    CREATE TABLE drift_log (
        id INTEGER PRIMARY KEY,
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        at TEXT NOT NULL,
        old TEXT NOT NULL,
        new TEXT NOT NULL
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- The search's metadata, so a PR shows in its inbox before it has
    -- synced. sync_error holds the error of a PR that has never synced
    -- successfully, because such a PR has no prs row to carry it.
    ALTER TABLE inbox_prs ADD COLUMN title TEXT NOT NULL DEFAULT '';
    ALTER TABLE inbox_prs ADD COLUMN author TEXT NOT NULL DEFAULT '';
    ALTER TABLE inbox_prs ADD COLUMN state TEXT NOT NULL DEFAULT '';
    ALTER TABLE inbox_prs ADD COLUMN is_draft INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE inbox_prs ADD COLUMN url TEXT NOT NULL DEFAULT '';
    ALTER TABLE inbox_prs ADD COLUMN updated_at TEXT NOT NULL DEFAULT '';
    ALTER TABLE inbox_prs ADD COLUMN sync_error TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- Sync errors of PRs that have neither a prs row nor an inbox_prs
    -- row, e.g. PRs synced on demand that no inbox covers.
    CREATE TABLE sync_errors (
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        error TEXT NOT NULL,
        PRIMARY KEY (repo, number)
    );
"#,
    ),
    Migration::ResetInboxes,
    Migration::Sql(
        r#"
    -- The PR's stack as JSON, NULL until a sync fetched it.
    ALTER TABLE prs ADD COLUMN stack TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- pushed_by is the JSON of an api::Person.
    ALTER TABLE versions ADD COLUMN pushed_by TEXT;
    ALTER TABLE versions ADD COLUMN pushed_by_is_guess INTEGER NOT NULL DEFAULT 0;

    -- GitHub users' display names and avatars, so that a sync only looks
    -- up users it hasn't seen recently. name and avatar_url are NULL for
    -- logins that aren't users, e.g. bots.
    CREATE TABLE users (
        login TEXT PRIMARY KEY,
        name TEXT,
        avatar_url TEXT,
        -- Unix seconds.
        fetched_at INTEGER NOT NULL
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- Claude Code sessions started from the UI, each in its own worktree.
    CREATE TABLE agents (
        -- Also Claude Code's session ID.
        id TEXT PRIMARY KEY,
        repo TEXT NOT NULL,
        pr_number INTEGER,
        title TEXT NOT NULL,
        branch TEXT NOT NULL,
        worktree TEXT NOT NULL,
        base_sha TEXT NOT NULL,
        status TEXT NOT NULL,
        -- Whether Claude Code created its session, so that later turns
        -- resume it.
        started INTEGER NOT NULL DEFAULT 0,
        cost_usd REAL NOT NULL DEFAULT 0,
        -- Unix seconds.
        created_at INTEGER NOT NULL
    );

    -- Each session's transcript; event is the JSON of an api::AgentEventKind.
    CREATE TABLE agent_events (
        agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
        seq INTEGER NOT NULL,
        event TEXT NOT NULL,
        PRIMARY KEY (agent_id, seq)
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- How full the context window is, NULL until Claude Code reports it.
    ALTER TABLE agents ADD COLUMN context_tokens INTEGER;
    ALTER TABLE agents ADD COLUMN context_window INTEGER;
"#,
    ),
    Migration::Sql(
        r#"
    -- Where wrapping up last landed the session's work, the JSON of an
    -- api::Landed; NULL until then.
    ALTER TABLE agents ADD COLUMN landed TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- The model Claude Code runs the session with, NULL until it starts.
    ALTER TABLE agents ADD COLUMN model TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- What deleted agent sessions left behind, as scans of their
    -- transcripts found it. The sessions are gone, so their details are
    -- copied rather than referenced.
    CREATE TABLE cleanup_items (
        id INTEGER PRIMARY KEY,
        repo TEXT NOT NULL,
        session_id TEXT NOT NULL,
        session_title TEXT NOT NULL,
        title TEXT NOT NULL,
        detail TEXT NOT NULL,
        -- Unix seconds.
        created_at INTEGER NOT NULL,
        -- The agent session the item was handed off to, if any.
        handed_off_to TEXT
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- Haiku's short summary of the first prompt, NULL until it's written.
    ALTER TABLE agents ADD COLUMN summary TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- The PRs each agent session opened, with their state as of the last
    -- poll: OPEN, MERGED or CLOSED.
    CREATE TABLE agent_prs (
        agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        state TEXT NOT NULL,
        PRIMARY KEY (agent_id, repo, number)
    );
"#,
    ),
    Migration::BackfillAgentPrs,
    Migration::Sql(
        r#"
    -- Whether the PR conflicted with its base at the last poll that could
    -- tell.
    ALTER TABLE agent_prs ADD COLUMN conflicting INTEGER NOT NULL DEFAULT 0;
"#,
    ),
    Migration::Sql(
        r#"
    -- The search's review thread counts and the state of the checks on
    -- the PR's head. The counts are NULL until a search fills them; ci is
    -- NULL when the head has no checks.
    ALTER TABLE inbox_prs ADD COLUMN threads_resolved INTEGER;
    ALTER TABLE inbox_prs ADD COLUMN threads_total INTEGER;
    ALTER TABLE inbox_prs ADD COLUMN ci TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- Images in sessions' transcripts, which events refer to by id.
    CREATE TABLE agent_images (
        id TEXT PRIMARY KEY,
        agent_id TEXT NOT NULL REFERENCES agents (id) ON DELETE CASCADE,
        mime TEXT NOT NULL,
        data BLOB NOT NULL
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- The PR's reviews, conversation, checks and merge state, the JSON of
    -- an api::ReviewInfo; NULL until a sync fetched them.
    ALTER TABLE prs ADD COLUMN review TEXT;
    -- The state of the checks on the head at the last successful sync;
    -- NULL when it had none.
    ALTER TABLE prs ADD COLUMN synced_ci TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- The search's review decision, an api::ReviewDecision as its JSON
    -- string (Approved, ChangesRequested, ...) like in prs.review; NULL
    -- when there's none.
    ALTER TABLE inbox_prs ADD COLUMN review_decision TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- Which agent backend runs the session, and the backend's own session
    -- ID once it created the session, when later turns resume it.
    ALTER TABLE agents ADD COLUMN backend TEXT NOT NULL DEFAULT 'claude';
    ALTER TABLE agents ADD COLUMN backend_session_id TEXT;
    UPDATE agents SET backend_session_id = id WHERE started = 1;
    ALTER TABLE agents DROP COLUMN started;

    -- The unit of cost: usd.
    ALTER TABLE agents RENAME COLUMN cost_usd TO cost;
    ALTER TABLE agents ADD COLUMN cost_unit TEXT NOT NULL DEFAULT 'usd';
"#,
    ),
    Migration::Sql(
        r#"
    -- The backend of the session the item was found in.
    ALTER TABLE cleanup_items ADD COLUMN backend TEXT NOT NULL DEFAULT 'claude';
"#,
    ),
    Migration::Sql(
        r#"
    -- Whether the inbox counts in the top bar's total. search_fetched
    -- and search_found record a truncated search: how many hits were
    -- fetched out of how many GitHub found, NULL otherwise.
    ALTER TABLE inboxes ADD COLUMN count_in_total INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE inboxes ADD COLUMN search_fetched INTEGER;
    ALTER TABLE inboxes ADD COLUMN search_found INTEGER;
"#,
    ),
    Migration::ResetInboxes,
    Migration::Sql(
        r#"
    -- Each configured repository's settings, the JSON of an
    -- api::RepoSettings. A repository without a row has the defaults.
    CREATE TABLE repo_settings (
        repo TEXT PRIMARY KEY,
        json TEXT NOT NULL
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- Who started the session, an api::SessionKind.
    ALTER TABLE agents ADD COLUMN kind TEXT NOT NULL DEFAULT 'interactive';

    -- The reviews of the viewer's PRs that the server started. A row
    -- outlives its session, which is deleted once it posted the review,
    -- and keeps the same commit of a PR from being reviewed twice.
    CREATE TABLE auto_reviews (
        id INTEGER PRIMARY KEY,
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        head_oid TEXT NOT NULL,
        title TEXT NOT NULL,
        url TEXT NOT NULL,
        -- NULL once the session is deleted.
        agent_id TEXT,
        -- An api::AutoReviewState: running, posted, unposted, failed or
        -- cancelled.
        state TEXT NOT NULL,
        -- Unix seconds.
        started_at INTEGER NOT NULL,
        finished_at INTEGER,
        cost REAL NOT NULL DEFAULT 0,
        cost_unit TEXT NOT NULL DEFAULT 'usd',
        error TEXT,
        UNIQUE (repo, number, head_oid)
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- The title and the state of the checks on the head of each PR a
    -- session opened. The title is NULL until a poll looks it up; ci is
    -- NULL when the head has no checks.
    ALTER TABLE agent_prs ADD COLUMN title TEXT;
    ALTER TABLE agent_prs ADD COLUMN ci TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- When the server emitted each event, in Unix milliseconds; NULL for
    -- events stored before times were recorded.
    ALTER TABLE agent_events ADD COLUMN at INTEGER;
"#,
    ),
    Migration::Sql(
        r#"
    -- The web draft each session started from; NULL for sessions that
    -- didn't start from one.
    ALTER TABLE agents ADD COLUMN draft_id TEXT;
    CREATE UNIQUE INDEX agents_draft_id ON agents (draft_id);
"#,
    ),
    Migration::Sql(
        r#"
    -- Whether the PR sits in a merge queue, as of the last sync;
    -- GitHub's state stays OPEN while one is, and joining a queue
    -- doesn't change updated_at. synced_queued is what the last sync
    -- reported, NULL for PRs synced before it existed.
    ALTER TABLE prs ADD COLUMN queued INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE prs ADD COLUMN synced_queued INTEGER;
    ALTER TABLE agent_prs ADD COLUMN queued INTEGER NOT NULL DEFAULT 0;
"#,
    ),
    Migration::BackgroundDefaults,
    Migration::Sql(
        r#"
    -- When each inbox's search last succeeded, in Unix seconds; NULL
    -- until the first one. The inboxes page shows it as the age of an
    -- inbox without background sync.
    ALTER TABLE inboxes ADD COLUMN searched_at INTEGER;
"#,
    ),
    Migration::Sql(
        r#"
    -- Each session's associated PRs include the PR it started from;
    -- the next poll looks up its state and title.
    INSERT OR IGNORE INTO agent_prs (agent_id, repo, number, state)
        SELECT id, repo, pr_number, 'OPEN' FROM agents WHERE pr_number IS NOT NULL;
"#,
    ),
    // Installs the default filters that count only human reviews as
    // active.
    Migration::ResetInboxes,
    // Installs the default filters that don't count a reviewer's
    // approval as returning the PR.
    Migration::ResetInboxes,
    Migration::Sql(
        r#"
    -- The session whose agent handed this one off with its handoff tool;
    -- NULL for the others. It may name a session that's gone.
    ALTER TABLE agents ADD COLUMN handed_off_from TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- A commit can be reviewed again when asked to from the PR's page,
    -- so instead of one review per commit there's at most one queued or
    -- running review per PR. manual marks the reviews asked for there.
    CREATE TABLE auto_reviews_new (
        id INTEGER PRIMARY KEY,
        repo TEXT NOT NULL,
        number INTEGER NOT NULL,
        head_oid TEXT NOT NULL,
        title TEXT NOT NULL,
        url TEXT NOT NULL,
        -- NULL once the session is deleted, and while queued.
        agent_id TEXT,
        -- An api::AutoReviewState: queued, running, posted, unposted,
        -- failed or cancelled.
        state TEXT NOT NULL,
        -- Unix seconds; while queued, when it was asked for.
        started_at INTEGER NOT NULL,
        finished_at INTEGER,
        cost REAL NOT NULL DEFAULT 0,
        cost_unit TEXT NOT NULL DEFAULT 'usd',
        error TEXT,
        manual INTEGER NOT NULL DEFAULT 0
    );
    INSERT INTO auto_reviews_new (id, repo, number, head_oid, title, url, agent_id, state,
                                  started_at, finished_at, cost, cost_unit, error)
        SELECT id, repo, number, head_oid, title, url, agent_id, state,
               started_at, finished_at, cost, cost_unit, error
        FROM auto_reviews;
    DROP TABLE auto_reviews;
    ALTER TABLE auto_reviews_new RENAME TO auto_reviews;
    -- The index below can't take two running reviews of a PR, which
    -- nothing should have started.
    UPDATE auto_reviews SET state = 'failed', finished_at = started_at,
        error = 'Another review of the PR was running.'
    WHERE state = 'running' AND id NOT IN
        (SELECT MAX(id) FROM auto_reviews WHERE state = 'running' GROUP BY repo, number);
    CREATE UNIQUE INDEX auto_reviews_active ON auto_reviews (repo, number)
        WHERE state IN ('queued', 'running');
    CREATE INDEX auto_reviews_pr ON auto_reviews (repo, number);
"#,
    ),
    // Installs the default inboxes named in the second person, with
    // the closed ones split into merged and unmerged.
    Migration::ResetInboxes,
    Migration::Sql(
        r#"
    -- What a review's session was and said, kept when the session is
    -- deleted so that the review's page can still show it. saved is the
    -- api::AgentSession as JSON; NULL while the session exists, and for
    -- reviews whose session was deleted before these were kept.
    ALTER TABLE auto_reviews ADD COLUMN saved TEXT;
    CREATE TABLE auto_review_events (
        review_id INTEGER NOT NULL REFERENCES auto_reviews (id) ON DELETE CASCADE,
        seq INTEGER NOT NULL,
        event TEXT NOT NULL,
        at INTEGER,
        PRIMARY KEY (review_id, seq)
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- Clears the drift that syncs reading GitHub's stale head right
    -- after a force push reported: a trailing version re-adding an
    -- earlier SHA that the next sync dropped. Each such drift_log row
    -- has old = new || ', vN=SHA' with SHA already in new. A PR keeps
    -- its drift if any of its rows is something else.
    UPDATE prs SET drift = NULL
    WHERE drift IS NOT NULL
      AND EXISTS (SELECT 1 FROM drift_log d
                  WHERE d.repo = prs.repo AND d.number = prs.number)
      AND NOT EXISTS (
        SELECT 1 FROM (
            SELECT d.new AS new,
                   substr(d.old, 1, length(d.new)) AS head,
                   substr(d.old, length(d.new) + 1, 2) AS sep,
                   substr(d.old, length(d.new) + 3) AS tail
            FROM drift_log d
            WHERE d.repo = prs.repo AND d.number = prs.number
        )
        WHERE NOT (
            new != ''
            AND head = new
            AND sep = ', '
            AND tail LIKE 'v%=%'
            AND instr(tail, ',') = 0
            AND instr(new || ',', substr(tail, instr(tail, '=')) || ',') > 0
        )
      );
"#,
    ),
    Migration::Sql(
        r#"
    -- The commands a prompt can start with, as the backend's latest
    -- session in the repository listed them: names is a JSON array.
    CREATE TABLE slash_commands (
        repo TEXT NOT NULL,
        backend TEXT NOT NULL,
        names TEXT NOT NULL,
        -- Unix seconds.
        updated_at INTEGER NOT NULL,
        PRIMARY KEY (repo, backend)
    );
    -- The commands the session's backend listed, as a JSON array; NULL
    -- until it has.
    ALTER TABLE agents ADD COLUMN slash_commands TEXT;
    -- How many of the repository's prompts started with each command.
    CREATE TABLE skill_uses (
        repo TEXT NOT NULL,
        name TEXT NOT NULL,
        count INTEGER NOT NULL,
        -- Unix seconds; NULL for uses whose time isn't known.
        last_used INTEGER,
        PRIMARY KEY (repo, name)
    );
"#,
    ),
    Migration::BackfillSkillUses,
    Migration::Sql(
        r#"
    -- The settings for every repository, the JSON of an
    -- api::GlobalSettings in the one row there is. Without the row the
    -- defaults apply.
    CREATE TABLE global_settings (
        id INTEGER PRIMARY KEY CHECK (id = 1),
        json TEXT NOT NULL
    );
"#,
    ),
    Migration::Sql(
        r#"
    -- Whether each session started terminal-only, without an agent. The
    -- event's JSON is the bare string.
    ALTER TABLE agents ADD COLUMN terminal_only INTEGER NOT NULL DEFAULT 0;
    UPDATE agents SET terminal_only = 1
        WHERE id IN (SELECT agent_id FROM agent_events WHERE event = '"terminal_only"');
"#,
    ),
    Migration::Sql(
        r#"
    -- For a skipped review, the earlier reviewed head whose changes are
    -- the same as this one's.
    ALTER TABLE auto_reviews ADD COLUMN same_as TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- The merge-base the PR's changes at head_oid were taken from when
    -- it was reviewed or skipped. A later sync recomputes the version's
    -- merge-base against the target branch's tip then, which for a PR
    -- stacked on another one moves when the stack is restacked.
    ALTER TABLE auto_reviews ADD COLUMN base TEXT;
"#,
    ),
    Migration::Sql(
        r#"
    -- Whether each session's last message asks the user for something;
    -- see api::AgentSession::needs_input.
    ALTER TABLE agents ADD COLUMN needs_input INTEGER NOT NULL DEFAULT 0;
"#,
    ),
    Migration::Sql(
        r#"
    -- Whether a check of whether the session needs input is running; see
    -- Db::fail_open_needs_input_checks.
    ALTER TABLE agents ADD COLUMN needs_input_check INTEGER NOT NULL DEFAULT 0;
"#,
    ),
    Migration::Sql(
        r#"
    -- Looks up a PR's inbox rows without the inbox, as Db::inbox_agents
    -- does for every agent_prs row on each agents event.
    CREATE INDEX inbox_prs_by_pr ON inbox_prs (repo, number);
"#,
    ),
    Migration::Sql(
        r#"
    -- What update_prs knows about a session's PR, see AssociatedPr.
    -- pushable is 0 for the PRs it leaves alone: merged and closed ones
    -- it's done with, and ones the session opened without it, e.g. with
    -- gh. position orders the others, bottom of the stack first.
    ALTER TABLE agent_prs ADD COLUMN pushable INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE agent_prs ADD COLUMN position INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE agent_prs ADD COLUMN url TEXT NOT NULL DEFAULT '';
    ALTER TABLE agent_prs ADD COLUMN branch TEXT NOT NULL DEFAULT '';
    ALTER TABLE agent_prs ADD COLUMN opened INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE agent_prs ADD COLUMN pushed INTEGER NOT NULL DEFAULT 0;
    ALTER TABLE agent_prs ADD COLUMN seen TEXT;
"#,
    ),
    Migration::AssociatePrs,
    Migration::Sql(
        r#"
    -- The branch the session's PRs last went into, the PR whose head it
    -- is, if any, and the last commit of it they had, see PrBase.
    ALTER TABLE agents ADD COLUMN pr_base_branch TEXT;
    ALTER TABLE agents ADD COLUMN pr_base_number INTEGER;
    ALTER TABLE agents ADD COLUMN pr_base_sha TEXT;
"#,
    ),
];

/// Applies migrations up to `target` (a schema version); each runs in
/// its own transaction.
fn migrate(conn: &mut Connection, target: usize) -> Result<()> {
    let current: usize = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
    for (i, m) in MIGRATIONS
        .iter()
        .enumerate()
        .skip(current)
        .take(target.saturating_sub(current))
    {
        let tx = conn.transaction()?;
        match m {
            Migration::Sql(sql) => tx.execute_batch(sql)?,
            Migration::ResetInboxes => {
                tx.execute("DELETE FROM inboxes", [])?;
                // The optional columns only exist once their migrations
                // have run; on a fresh database this runs at an older
                // position where they don't exist yet.
                let existing: Vec<String> = tx
                    .prepare("SELECT name FROM pragma_table_info('inboxes')")?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                let mut columns = vec!["name", "filter", "position"];
                for optional in ["count_in_total", "sync_in_background"] {
                    if existing.iter().any(|c| c == optional) {
                        columns.push(optional);
                    }
                }
                let insert = format!(
                    "INSERT INTO inboxes ({}) VALUES ({})",
                    columns.join(", "),
                    vec!["?"; columns.len()].join(", ")
                );
                let mut stmt = tx.prepare(&insert)?;
                for (position, inbox) in crate::inboxes::DEFAULT_INBOXES.iter().enumerate() {
                    let position = position as i64;
                    let mut values: Vec<&dyn rusqlite::types::ToSql> =
                        vec![&inbox.name, &inbox.filter, &position];
                    if columns.contains(&"count_in_total") {
                        values.push(&inbox.count_in_total);
                    }
                    if columns.contains(&"sync_in_background") {
                        values.push(&inbox.sync_in_background);
                    }
                    stmt.execute(values.as_slice())?;
                }
            }
            Migration::BackfillAgentPrs => backfill_agent_prs(&tx)?,
            Migration::BackfillSkillUses => backfill_skill_uses(&tx)?,
            Migration::AssociatePrs => associate_prs(&tx)?,
            Migration::BackgroundDefaults => {
                tx.execute_batch(
                    "ALTER TABLE inboxes ADD COLUMN sync_in_background INTEGER NOT NULL DEFAULT 0;",
                )?;
                for default in crate::inboxes::DEFAULT_INBOXES
                    .iter()
                    .filter(|d| d.sync_in_background)
                {
                    tx.execute(
                        "UPDATE inboxes SET sync_in_background = 1
                         WHERE name = ? AND filter = ?",
                        params![default.name, default.filter],
                    )?;
                }
            }
        }
        tx.pragma_update(None, "user_version", i + 1)?;
        tx.commit()?;
    }
    Ok(())
}

fn backfill_agent_prs(conn: &Connection) -> Result<()> {
    let agents: Vec<(String, String)> = conn
        .prepare("SELECT id, repo FROM agents")?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    let mut events =
        conn.prepare("SELECT event FROM agent_events WHERE agent_id = ? ORDER BY seq")?;
    for (id, repo) in agents {
        let mut opened = crate::agent::OpenedPrs::default();
        let mut prs = Vec::new();
        for json in events.query_map([&id], |r| r.get::<_, String>(0))? {
            // Events that no longer parse can't have opened a PR.
            if let Ok(kind) = serde_json::from_str::<AgentEventKind>(&json?) {
                prs.extend(opened.see(&repo, &kind));
            }
        }
        for key in prs {
            conn.execute(
                "INSERT OR IGNORE INTO agent_prs (agent_id, repo, number, state)
                 VALUES (?, ?, ?, 'OPEN')",
                params![id, key.repo, key.number],
            )?;
        }
    }
    Ok(())
}

/// Fills in `agent_prs`' columns about pushing for the sessions from
/// before they existed, whose `landed` listed the PRs they managed.
///
/// A session is associated with the PRs it managed, the one it started
/// from, and those another session took over from it. The head it last saw
/// is only known for PRs it hadn't pushed to; for the others it stays
/// empty and `update_prs` works it out from the worktree. Which of the PRs
/// a session opened wasn't recorded either, so a PR only counts as opened
/// by it when nothing speaks against that: a PR wrongly taken for the
/// session's own would be closed when the session leaves it out.
fn associate_prs(conn: &Connection) -> Result<()> {
    struct Old {
        id: String,
        repo: String,
        source: Option<u64>,
        branch: String,
        created_at: i64,
        /// Number, URL, branch, and the head for a PR not pushed to yet.
        landed: Vec<(u64, String, String, Option<String>)>,
    }
    let mut sessions: Vec<Old> = conn
        .prepare("SELECT id, repo, pr_number, branch, created_at, landed FROM agents")?
        .query_map([], |r| {
            Ok((
                Old {
                    id: r.get(0)?,
                    repo: r.get(1)?,
                    source: r.get(2)?,
                    branch: r.get(3)?,
                    created_at: r.get(4)?,
                    landed: Vec::new(),
                },
                r.get::<_, Option<String>>(5)?,
            ))
        })?
        .collect::<rusqlite::Result<Vec<_>>>()?
        .into_iter()
        .map(|(mut old, landed)| {
            let landed: serde_json::Value = landed
                .and_then(|json| serde_json::from_str(&json).ok())
                .unwrap_or_default();
            let one = &landed["pull_request"];
            let prs = match landed["stack"]["prs"].as_array() {
                Some(prs) => prs.clone(),
                None if one.is_object() => vec![one.clone()],
                None => Vec::new(),
            };
            old.landed = prs
                .iter()
                .enumerate()
                .filter_map(|(i, pr)| {
                    let text = |field: &str| pr[field].as_str().unwrap_or_default().to_owned();
                    // Landed before branches were recorded: the branch is
                    // the one its position had.
                    let branch = match text("branch") {
                        b if b.is_empty() => crate::agent::stack_branch(&old.branch, i),
                        b => b,
                    };
                    let lease = pr["lease"].as_str().map(str::to_owned);
                    Some((pr["number"].as_u64()?, text("url"), branch, lease))
                })
                .collect();
            old
        })
        .collect();
    let managed: std::collections::BTreeSet<(String, u64)> = sessions
        .iter()
        .flat_map(|s| s.landed.iter().map(|pr| (s.repo.clone(), pr.0)))
        .collect();
    for s in &mut sessions {
        // What the transcript shows the session landed, also what another
        // one took over since.
        let mut landed_before = std::collections::BTreeSet::new();
        let events: Vec<String> = conn
            .prepare(
                r#"SELECT event FROM agent_events WHERE agent_id = ? AND event LIKE '{"landed":%'"#,
            )?
            .query_map([&s.id], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for json in events {
            if let Ok(AgentEventKind::Landed(landed)) = serde_json::from_str(&json) {
                landed_before.extend(landed.prs().iter().map(|pr| pr.number));
            }
        }
        let took_some: bool = conn.query_row(
            r#"SELECT EXISTS (SELECT 1 FROM agent_events WHERE agent_id = ?
               AND event LIKE '{"tool_use":%' AND event LIKE '%manage_prs"%')"#,
            [&s.id],
            |r| r.get(0),
        )?;
        let open: Vec<u64> = conn
            .prepare(
                "SELECT number FROM agent_prs
                 WHERE agent_id = ? AND repo = ? AND state = 'OPEN' ORDER BY number",
            )?
            .query_map(params![s.id, s.repo], |r| r.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        let mut prs = Vec::new();
        for number in open {
            let source = s.source == Some(number);
            let lost =
                landed_before.contains(&number) || managed.contains(&(s.repo.clone(), number));
            if s.landed.iter().any(|pr| pr.0 == number) || !(source || lost) {
                continue;
            }
            let synced: Option<(String, String)> = conn
                .query_row(
                    "SELECT url, head_ref FROM prs WHERE repo = ? AND number = ?",
                    params![s.repo, number],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?;
            // Without its branch the PR can't be pushed to.
            let Some((url, branch)) = synced else {
                continue;
            };
            let at = match source {
                true => 0,
                false => prs.len(),
            };
            prs.insert(at, (number, url, branch, None));
        }
        // A PR the session managed without a lease is one it pushed to.
        let pushed: Vec<u64> = s
            .landed
            .iter()
            .filter(|pr| pr.3.is_none())
            .map(|pr| pr.0)
            .collect();
        prs.append(&mut s.landed);
        for (position, (number, url, branch, lease)) in prs.iter().enumerate() {
            // The first session that had a PR made after the session
            // started is taken for the one that opened it.
            let opened: bool = !took_some
                && s.source != Some(*number)
                && lease.is_none()
                && conn.query_row(
                    "SELECT EXISTS (
                         SELECT 1 FROM prs WHERE repo = ?1 AND number = ?2
                           AND CAST(strftime('%s', created_at) AS INTEGER) >= ?3)
                       AND NOT EXISTS (
                         SELECT 1 FROM agent_prs mine JOIN agent_prs other
                           ON other.repo = mine.repo AND other.number = mine.number
                              AND other.rowid < mine.rowid
                         WHERE mine.agent_id = ?4 AND mine.repo = ?1 AND mine.number = ?2)",
                    params![s.repo, number, s.created_at, s.id],
                    |r| r.get(0),
                )?;
            conn.execute(
                "INSERT INTO agent_prs
                     (agent_id, repo, number, state, pushable, position, url, branch, opened,
                      pushed, seen)
                 VALUES (?1, ?2, ?3, 'OPEN', 1, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (agent_id, repo, number) DO UPDATE SET
                     pushable = 1, position = ?4, url = ?5, branch = ?6, opened = ?7,
                     pushed = ?8, seen = ?9",
                params![
                    s.id,
                    s.repo,
                    number,
                    position as i64,
                    url,
                    branch,
                    opened,
                    pushed.contains(number) || landed_before.contains(number) || opened,
                    lease
                ],
            )?;
        }
    }
    Ok(())
}

fn backfill_skill_uses(conn: &Connection) -> Result<()> {
    // Events are stored with their kind as the only key, so the prefix
    // finds these prompts without loading the other events. Their times
    // are in milliseconds.
    let prompts: Vec<(String, String, Option<i64>)> = conn
        .prepare(
            r#"SELECT a.repo, e.event, e.at / 1000 FROM agent_events e
             JOIN agents a ON a.id = e.agent_id
             WHERE a.kind != 'auto_review' AND e.event LIKE '{"prompt":"/%'"#,
        )?
        .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (repo, json, at) in prompts {
        if let Ok(AgentEventKind::Prompt(prompt)) = serde_json::from_str(&json)
            && let Some(name) = leading_command(&prompt)
        {
            count_skill_use(conn, &repo, name, at)?;
        }
    }
    Ok(())
}

/// Adds a use of the command `name` in `repo` at `at`.
fn count_skill_use(conn: &Connection, repo: &str, name: &str, at: Option<i64>) -> Result<()> {
    conn.execute(
        "INSERT INTO skill_uses (repo, name, count, last_used) VALUES (?1, ?2, 1, ?3)
         ON CONFLICT (repo, name) DO UPDATE SET
             count = count + 1,
             last_used = MAX(COALESCE(last_used, excluded.last_used), COALESCE(excluded.last_used, last_used))",
        params![repo, name, at],
    )?;
    Ok(())
}

pub struct Db {
    conn: Mutex<Connection>,
    /// Held for as long as the database is open, so that a second server
    /// can't open it too. A second server would mark the first one's
    /// running sessions as interrupted.
    _lock: Option<std::fs::File>,
}

/// PR metadata from GitHub.
#[derive(Clone, Debug)]
pub struct PrMeta {
    pub key: PrKey,
    pub title: String,
    pub body: String,
    pub author: String,
    pub state: String,
    pub is_draft: bool,
    /// In a merge queue.
    pub queued: bool,
    pub url: String,
    pub created_at: String,
    pub updated_at: String,
    pub base_ref: String,
    pub head_ref: String,
    pub head_oid: String,
    /// The combined state of the checks on the head.
    pub ci: Option<CiStatus>,
    /// `None` keeps the stored one.
    pub review: Option<ReviewInfo>,
    /// Why `review` is `None` although the sync succeeded.
    pub review_error: Option<String>,
}

/// What was true at a PR's last successful sync.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SyncMark {
    pub updated_at: String,
    pub head_oid: String,
    /// Checks finishing don't change `updated_at`.
    pub ci: Option<CiStatus>,
    /// Whether the sync's own combined state, which leaves out superseded
    /// runs, said checks were running. GitHub's `ci` stays failing while
    /// a superseded run failed, so it doesn't change when they finish.
    pub checks_running: bool,
    /// Whether the PR was in a merge queue at the last sync; `None` for
    /// rows synced before it was recorded.
    pub queued: Option<bool>,
}

/// A PR that a session may push to with `update_prs`: it opened it,
/// joined it with `manage_prs`, or was started on it or on one below it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AssociatedPr {
    pub number: u64,
    pub url: String,
    /// Its head branch.
    pub branch: String,
    /// Whether the session opened it.
    pub opened: bool,
    /// Whether the session ever changed its commits.
    pub pushed: bool,
    /// The head the session last saw: the one it started from, joined at,
    /// or last pushed. `None` when that isn't known, for a session from
    /// before it was recorded.
    pub seen: Option<String>,
}

/// The branch a session's bottom PR goes into.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PrBase {
    pub branch: String,
    /// The PR it's the head of, if it's known to be one's.
    pub number: Option<u64>,
    /// The last of its commits that the session's work had.
    pub sha: Option<String>,
}

fn kind_str(k: VersionKind) -> &'static str {
    match k {
        VersionKind::Initial => "initial",
        VersionKind::Push => "push",
        VersionKind::ForcePush => "force_push",
    }
}

fn ci_str(c: CiStatus) -> &'static str {
    match c {
        CiStatus::Passing => "passing",
        CiStatus::Failing => "failing",
        CiStatus::Running => "running",
    }
}

fn parse_ci(s: &str) -> Option<CiStatus> {
    match s {
        "passing" => Some(CiStatus::Passing),
        "failing" => Some(CiStatus::Failing),
        "running" => Some(CiStatus::Running),
        _ => None,
    }
}

/// A review decision as its JSON string, the form `prs.review` stores it
/// in, so that queries can compare the two.
fn decision_str(d: ReviewDecision) -> String {
    match serde_json::to_value(d) {
        Ok(serde_json::Value::String(s)) => s,
        _ => unreachable!("a ReviewDecision serializes as a string"),
    }
}

fn parse_decision(s: &str) -> ReviewDecision {
    // Unknown strings become ReviewDecision::Unknown.
    serde_json::from_value(serde_json::Value::String(s.to_owned()))
        .unwrap_or(ReviewDecision::Unknown)
}

fn parse_kind(s: &str) -> VersionKind {
    match s {
        "initial" => VersionKind::Initial,
        "push" => VersionKind::Push,
        _ => VersionKind::ForcePush,
    }
}

/// Locks `<path>.lock`; the lock goes away with the process, however it
/// ends.
fn lock(path: &Path) -> Result<std::fs::File> {
    let mut name = path.as_os_str().to_owned();
    name.push(".lock");
    let lock_path = Path::new(&name);
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(lock_path)
        .with_context(|| format!("can't open {}", lock_path.display()))?;
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => anyhow::bail!(
            "another server is using {}; give this one its own with --db",
            path.display()
        ),
        Err(std::fs::TryLockError::Error(e)) => {
            Err(e).with_context(|| format!("can't lock {}", lock_path.display()))
        }
    }
}

impl Db {
    pub fn open(path: &Path) -> Result<Db> {
        if let Some(dir) = path.parent() {
            std::fs::create_dir_all(dir)?;
        }
        let lock = lock(path)?;
        let conn =
            Connection::open(path).with_context(|| format!("can't open {}", path.display()))?;
        Self::init(conn, Some(lock))
    }

    #[cfg(test)]
    pub fn in_memory() -> Db {
        Self::init(Connection::open_in_memory().unwrap(), None).unwrap()
    }

    fn init(mut conn: Connection, lock: Option<std::fs::File>) -> Result<Db> {
        conn.pragma_update(None, "foreign_keys", true)?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        migrate(&mut conn, MIGRATIONS.len())?;
        Ok(Db {
            conn: Mutex::new(conn),
            _lock: lock,
        })
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.conn.lock().unwrap()
    }

    pub fn inboxes(&self) -> Result<Vec<Inbox>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, name, filter, position, count_in_total, sync_in_background FROM inboxes
             ORDER BY position, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(Inbox {
                id: r.get(0)?,
                name: r.get(1)?,
                filter: r.get(2)?,
                position: r.get(3)?,
                count_in_total: r.get(4)?,
                sync_in_background: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The repository's settings; the defaults until some are saved.
    pub fn repo_settings(&self, repo: &str) -> Result<RepoSettings> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT json FROM repo_settings WHERE repo = ?",
                [repo],
                |r| r.get(0),
            )
            .optional()?;
        Ok(match json {
            Some(json) => serde_json::from_str(&json)?,
            None => RepoSettings::default(),
        })
    }

    pub fn set_repo_settings(&self, repo: &str, settings: &RepoSettings) -> Result<()> {
        self.conn().execute(
            "INSERT INTO repo_settings (repo, json) VALUES (?, ?)
             ON CONFLICT (repo) DO UPDATE SET json = excluded.json",
            params![repo, serde_json::to_string(settings)?],
        )?;
        Ok(())
    }

    /// The settings for every repository; the defaults until some are
    /// saved.
    pub fn global_settings(&self) -> Result<GlobalSettings> {
        let json: Option<String> = self
            .conn()
            .query_row("SELECT json FROM global_settings WHERE id = 1", [], |r| {
                r.get(0)
            })
            .optional()?;
        Ok(match json {
            Some(json) => serde_json::from_str(&json)?,
            None => GlobalSettings::default(),
        })
    }

    pub fn set_global_settings(&self, settings: &GlobalSettings) -> Result<()> {
        self.conn().execute(
            "INSERT INTO global_settings (id, json) VALUES (1, ?)
             ON CONFLICT (id) DO UPDATE SET json = excluded.json",
            [serde_json::to_string(settings)?],
        )?;
        Ok(())
    }

    pub fn inbox_error(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT error FROM inboxes WHERE id = ?", [id], |r| r.get(0))
            .optional()?
            .flatten())
    }

    /// How much of the inbox's last search wasn't fetched, if it was
    /// truncated.
    pub fn inbox_truncation(&self, id: i64) -> Result<Option<grenadine_core::api::Truncation>> {
        let row: Option<(Option<u32>, Option<u32>)> = self
            .conn()
            .query_row(
                "SELECT search_fetched, search_found FROM inboxes WHERE id = ?",
                [id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(row
            .and_then(|(f, n)| f.zip(n))
            .map(|(fetched, found)| grenadine_core::api::Truncation { fetched, found }))
    }

    pub fn create_inbox(&self, edit: &InboxEdit) -> Result<i64> {
        let conn = self.conn();
        let position = match edit.position {
            Some(p) => p,
            None => conn.query_row(
                "SELECT COALESCE(MAX(position) + 1, 0) FROM inboxes",
                [],
                |r| r.get(0),
            )?,
        };
        conn.execute(
            "INSERT INTO inboxes (name, filter, position, count_in_total, sync_in_background)
             VALUES (?, ?, ?, ?, ?)",
            params![
                edit.name,
                edit.filter,
                position,
                edit.count_in_total,
                edit.sync_in_background
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Returns false when there is no such inbox.
    pub fn update_inbox(&self, id: i64, edit: &InboxEdit) -> Result<bool> {
        let n = self.conn().execute(
            "UPDATE inboxes SET name = ?, filter = ?, position = COALESCE(?, position),
                count_in_total = ?, sync_in_background = ?, error = NULL WHERE id = ?",
            params![
                edit.name,
                edit.filter,
                edit.position,
                edit.count_in_total,
                edit.sync_in_background,
                id
            ],
        )?;
        Ok(n > 0)
    }

    pub fn delete_inbox(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM inboxes WHERE id = ?", [id])?
            > 0)
    }

    /// Records the outcome of an inbox's search. The rows reflect exactly
    /// the latest search, in rank order; a PR that is listed again keeps
    /// its sync_error. `truncated` says how much of the search GitHub
    /// found that wasn't fetched; a failed search keeps the old rows and
    /// the old truncation.
    pub fn set_inbox_results(
        &self,
        id: i64,
        result: std::result::Result<&[crate::github::Hit], &str>,
        truncated: Option<grenadine_core::api::Truncation>,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        match result {
            Ok(hits) => {
                for (rank, h) in hits.iter().enumerate() {
                    tx.execute(
                        "INSERT INTO inbox_prs
                            (inbox_id, repo, number, rank, title, author, state, is_draft, url, updated_at,
                             threads_resolved, threads_total, ci, review_decision)
                         VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)
                         ON CONFLICT (inbox_id, repo, number) DO UPDATE SET
                            rank = excluded.rank, title = excluded.title, author = excluded.author,
                            state = excluded.state, is_draft = excluded.is_draft, url = excluded.url,
                            updated_at = excluded.updated_at,
                            threads_resolved = excluded.threads_resolved,
                            threads_total = excluded.threads_total, ci = excluded.ci,
                            review_decision = excluded.review_decision",
                        params![
                            id,
                            h.key.repo,
                            h.key.number,
                            rank,
                            h.title,
                            h.author,
                            h.state,
                            h.is_draft,
                            h.url,
                            h.updated_at,
                            h.threads.resolved,
                            h.threads.total,
                            h.ci.map(ci_str),
                            h.review_decision.map(decision_str),
                        ],
                    )?;
                }
                // Rows for PRs the search no longer reports go away.
                let mut sql = String::from("DELETE FROM inbox_prs WHERE inbox_id = ?");
                if !hits.is_empty() {
                    sql += " AND (repo, number) NOT IN (VALUES ";
                    sql += &vec!["(?, ?)"; hits.len()].join(",");
                    sql += ")";
                }
                let mut args: Vec<&dyn rusqlite::ToSql> = vec![&id];
                for h in hits {
                    args.push(&h.key.repo);
                    args.push(&h.key.number);
                }
                tx.execute(&sql, rusqlite::params_from_iter(args))?;
                tx.execute(
                    "UPDATE inboxes SET error = NULL, search_fetched = ?, search_found = ?,
                        searched_at = unixepoch() WHERE id = ?",
                    params![truncated.map(|t| t.fetched), truncated.map(|t| t.found), id],
                )?;
            }
            // Keep the previous results; a transient error shouldn't empty
            // the inbox.
            Err(e) => {
                tx.execute("UPDATE inboxes SET error = ? WHERE id = ?", params![e, id])?;
            }
        }
        tx.commit()?;
        Ok(())
    }

    pub fn inbox_prs(&self, id: i64) -> Result<Vec<PrSummary>> {
        let conn = self.conn();
        // Rows that still have the migration's empty defaults take their
        // fields from prs until the next poll rewrites them. The review
        // decision comes from the PR's last sync once one read the
        // reviews: it's what the PR's page shows, and a resync after the
        // viewer reviewed it updates it before the next search does. So
        // does the state of the checks, which leaves out the runs that
        // later runs superseded, but only while the search still reports
        // what GitHub said at that sync; otherwise the search is newer.
        let mut stmt = conn.prepare(
            "SELECT i.repo, i.number,
                    CASE WHEN i.title = '' THEN COALESCE(p.title, '') ELSE i.title END,
                    CASE WHEN i.title = '' THEN COALESCE(p.author, '') ELSE i.author END,
                    CASE WHEN i.title = '' THEN COALESCE(p.state, '') ELSE i.state END,
                    CASE WHEN i.title = '' THEN COALESCE(p.is_draft, 0) ELSE i.is_draft END,
                    CASE WHEN i.title = '' THEN COALESCE(p.updated_at, '') ELSE i.updated_at END,
                    CASE WHEN i.title = '' THEN COALESCE(p.url, '') ELSE i.url END,
                    (SELECT COUNT(*) FROM versions v WHERE v.repo = i.repo AND v.number = i.number),
                    p.repo IS NOT NULL,
                    CASE WHEN p.repo IS NULL THEN i.sync_error END,
                    p.stack, i.threads_resolved, i.threads_total,
                    CASE WHEN p.review IS NOT NULL AND p.synced_ci IS i.ci
                         THEN lower(json_extract(p.review, '$.ci')) ELSE i.ci END,
                    CASE WHEN p.review IS NULL THEN i.review_decision
                         ELSE json_extract(p.review, '$.decision') END,
                    COALESCE(p.queued, 0)
             FROM inbox_prs i LEFT JOIN prs p ON p.repo = i.repo AND p.number = i.number
             WHERE i.inbox_id = ? ORDER BY i.rank",
        )?;
        let rows = stmt.query_map([id], |r| {
            let stack = parse_stack(r.get(11)?);
            let mut summary =
                summary_from_row(r, r.get(9)?, r.get(10)?, stack.as_ref(), r.get(16)?)?;
            let (resolved, total): (Option<u32>, Option<u32>) = (r.get(12)?, r.get(13)?);
            summary.threads = resolved
                .zip(total)
                .map(|(resolved, total)| ThreadCounts { resolved, total });
            summary.ci = r
                .get::<_, Option<String>>(14)?
                .as_deref()
                .and_then(parse_ci);
            summary.review_decision = r.get::<_, Option<String>>(15)?.map(|s| parse_decision(&s));
            Ok(summary)
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn sync_mark(&self, key: &PrKey) -> Result<Option<SyncMark>> {
        type Row = (
            Option<String>,
            Option<String>,
            Option<String>,
            bool,
            Option<bool>,
        );
        let row: Option<Row> = self
            .conn()
            .query_row(
                "SELECT synced_updated_at, synced_head_oid, synced_ci,
                        COALESCE(json_extract(review, '$.ci') = 'Running', 0),
                        synced_queued
                 FROM prs WHERE repo = ? AND number = ?",
                params![key.repo, key.number],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        Ok(match row {
            Some((Some(updated_at), Some(head_oid), ci, checks_running, queued)) => {
                Some(SyncMark {
                    updated_at,
                    head_oid,
                    ci: ci.as_deref().and_then(parse_ci),
                    checks_running,
                    queued,
                })
            }
            _ => None,
        })
    }

    pub fn versions(&self, key: &PrKey) -> Result<Vec<Version>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT idx, sha, merge_base, kind, pushed_at, missing, pushed_by, pushed_by_is_guess
             FROM versions WHERE repo = ? AND number = ? ORDER BY idx",
        )?;
        let rows = stmt.query_map(params![key.repo, key.number], |r| {
            Ok(Version {
                number: r.get(0)?,
                sha: r.get(1)?,
                merge_base: r.get(2)?,
                kind: parse_kind(&r.get::<_, String>(3)?),
                pushed_at: r.get(4)?,
                missing: r.get(5)?,
                pushed_by: r
                    .get::<_, Option<String>>(6)?
                    .and_then(|j| serde_json::from_str(&j).ok()),
                pushed_by_is_guess: r.get(7)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The cached users among `logins` that were fetched at or after
    /// `since` (Unix seconds). A login that isn't a user maps to `None`.
    pub fn cached_users(
        &self,
        logins: &[String],
        since: i64,
    ) -> Result<BTreeMap<String, Option<Person>>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT name, avatar_url FROM users WHERE login = ? AND fetched_at >= ?")?;
        let mut out = BTreeMap::new();
        for login in logins {
            let row: Option<(Option<String>, Option<String>)> = stmt
                .query_row(params![login, since], |r| Ok((r.get(0)?, r.get(1)?)))
                .optional()?;
            if let Some((name, avatar_url)) = row {
                let known = name.is_some() || avatar_url.is_some();
                out.insert(
                    login.clone(),
                    known.then(|| Person {
                        login: Some(login.clone()),
                        name,
                        avatar_url,
                    }),
                );
            }
        }
        Ok(out)
    }

    /// Caches the outcome of looking up `logins` at `at` (Unix seconds).
    /// Logins missing from `found` are cached as not being users.
    pub fn store_users(
        &self,
        logins: &[String],
        found: &BTreeMap<String, Person>,
        at: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for login in logins {
            let p = found.get(login);
            tx.execute(
                "INSERT INTO users (login, name, avatar_url, fetched_at) VALUES (?, ?, ?, ?)
                 ON CONFLICT (login) DO UPDATE SET
                    name = excluded.name, avatar_url = excluded.avatar_url,
                    fetched_at = excluded.fetched_at",
                params![
                    login,
                    p.and_then(|p| p.name.as_deref()),
                    p.and_then(|p| p.avatar_url.as_deref()),
                    at
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Stores the result of a successful sync. A `stack` of `None` keeps
    /// the stored stack, and so does a `meta.review` of `None` the stored
    /// review; `meta.review_error` becomes the PR's sync error.
    pub fn store_sync(
        &self,
        meta: &PrMeta,
        versions: &[Version],
        comments: &[ReviewComment],
        stack: Option<&Stack>,
        approximate: bool,
        drift: Option<(&str, &str)>,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let key = &meta.key;
        let drift_text = drift
            .map(|(old, new)| format!("Versions changed on recomputation: was {old}, now {new}"));
        let stack_json = stack.map(serde_json::to_string).transpose()?;
        let review_json = meta
            .review
            .as_ref()
            .map(serde_json::to_string)
            .transpose()?;
        tx.execute(
            "INSERT INTO prs (repo, number, title, body, author, state, is_draft, url, created_at, updated_at,
                              base_ref, head_ref, head_oid, approximate, drift, sync_error,
                              synced_updated_at, synced_head_oid, stack, review, synced_ci,
                              queued, synced_queued)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?19, ?10, ?13, ?16, ?17, ?18,
                     ?20, ?20)
             ON CONFLICT (repo, number) DO UPDATE SET
                title = ?3, body = ?4, author = ?5, state = ?6, is_draft = ?7, url = ?8, created_at = ?9,
                updated_at = ?10, base_ref = ?11, head_ref = ?12, head_oid = ?13, approximate = ?14,
                drift = COALESCE(?15, drift), sync_error = ?19,
                synced_updated_at = ?10, synced_head_oid = ?13, stack = COALESCE(?16, stack),
                review = COALESCE(?17, review), synced_ci = ?18,
                queued = ?20, synced_queued = ?20",
            params![
                key.repo,
                key.number,
                meta.title,
                meta.body,
                meta.author,
                meta.state,
                meta.is_draft,
                meta.url,
                meta.created_at,
                meta.updated_at,
                meta.base_ref,
                meta.head_ref,
                meta.head_oid,
                approximate,
                drift_text,
                stack_json,
                review_json,
                meta.ci.map(ci_str),
                meta.review_error,
                meta.queued,
            ],
        )?;
        // The error a not-yet-synced listing carried is now obsolete.
        tx.execute(
            "UPDATE inbox_prs SET sync_error = NULL WHERE repo = ? AND number = ?",
            params![key.repo, key.number],
        )?;
        tx.execute(
            "DELETE FROM sync_errors WHERE repo = ? AND number = ?",
            params![key.repo, key.number],
        )?;
        if let Some((old, new)) = drift {
            tx.execute(
                "INSERT INTO drift_log (repo, number, at, old, new) VALUES (?, ?, datetime('now'), ?, ?)",
                params![key.repo, key.number, old, new],
            )?;
        }
        tx.execute(
            "DELETE FROM versions WHERE repo = ? AND number = ?",
            params![key.repo, key.number],
        )?;
        for v in versions {
            let pushed_by = v
                .pushed_by
                .as_ref()
                .map(serde_json::to_string)
                .transpose()?;
            tx.execute(
                "INSERT INTO versions (repo, number, idx, sha, merge_base, kind, pushed_at, missing,
                                       pushed_by, pushed_by_is_guess)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
                params![
                    key.repo,
                    key.number,
                    v.number,
                    v.sha,
                    v.merge_base,
                    kind_str(v.kind),
                    v.pushed_at,
                    v.missing,
                    pushed_by,
                    v.pushed_by_is_guess
                ],
            )?;
        }
        tx.execute(
            "DELETE FROM comments WHERE repo = ? AND number = ?",
            params![key.repo, key.number],
        )?;
        for c in comments {
            tx.execute(
                "INSERT INTO comments (repo, number, id, json) VALUES (?, ?, ?, ?)",
                params![key.repo, key.number, c.id, serde_json::to_string(c)?],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// The stored title, `None` before the PR's first sync.
    pub fn pr_title(&self, key: &PrKey) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT title FROM prs WHERE repo = ? AND number = ?",
                params![key.repo, key.number],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Records a failed sync. The error goes wherever the PR is known; a
    /// PR that has never synced and isn't in any inbox only has its
    /// sync_errors row.
    pub fn store_sync_error(&self, key: &PrKey, error: &str) -> Result<()> {
        let conn = self.conn();
        conn.execute(
            "UPDATE prs SET sync_error = ? WHERE repo = ? AND number = ?",
            params![error, key.repo, key.number],
        )?;
        conn.execute(
            "UPDATE inbox_prs SET sync_error = ? WHERE repo = ? AND number = ?",
            params![error, key.repo, key.number],
        )?;
        conn.execute(
            "INSERT INTO sync_errors (repo, number, error) VALUES (?, ?, ?)
             ON CONFLICT (repo, number) DO UPDATE SET error = excluded.error",
            params![key.repo, key.number, error],
        )?;
        Ok(())
    }

    /// The last sync error of a PR, wherever it was recorded.
    pub fn pr_sync_error(&self, key: &PrKey) -> Result<Option<String>> {
        self.conn()
            .query_row(
                "SELECT COALESCE(
                     (SELECT sync_error FROM prs WHERE repo = ? AND number = ?),
                     (SELECT error FROM sync_errors WHERE repo = ? AND number = ?),
                     (SELECT sync_error FROM inbox_prs
                      WHERE repo = ? AND number = ? AND sync_error IS NOT NULL LIMIT 1))",
                params![
                    key.repo, key.number, key.repo, key.number, key.repo, key.number
                ],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    /// When the inbox's search last succeeded (Unix seconds); `None` when
    /// it never did.
    pub fn inbox_searched_at(&self, id: i64) -> Result<Option<i64>> {
        Ok(self
            .conn()
            .query_row("SELECT searched_at FROM inboxes WHERE id = ?", [id], |r| {
                r.get(0)
            })
            .optional()?
            .flatten())
    }

    /// Whether a PR is in the latest results of an inbox that syncs in
    /// background.
    pub fn in_background_inbox(&self, key: &PrKey) -> Result<bool> {
        self.conn()
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM inbox_prs p
                               JOIN inboxes i ON i.id = p.inbox_id
                               WHERE p.repo = ? AND p.number = ? AND i.sync_in_background)",
                params![key.repo, key.number],
                |r| r.get(0),
            )
            .map_err(Into::into)
    }

    pub fn pr(&self, key: &PrKey) -> Result<Option<PrDetail>> {
        let row = {
            let conn = self.conn();
            conn.query_row(
                "SELECT p.repo, p.number, p.title, p.author, p.state, p.is_draft, p.updated_at, p.url,
                        (SELECT COUNT(*) FROM versions v WHERE v.repo = p.repo AND v.number = p.number),
                        p.body, p.base_ref, p.head_ref, p.approximate, p.drift, p.sync_error, p.stack,
                        p.review, p.queued, p.created_at
                 FROM prs p WHERE p.repo = ? AND p.number = ?",
                params![key.repo, key.number],
                |r| {
                    let stack = parse_stack(r.get(15)?);
                    Ok((
                        summary_from_row(r, true, None, stack.as_ref(), r.get(17)?)?,
                        r.get::<_, String>(9)?,
                        r.get::<_, String>(10)?,
                        r.get::<_, String>(11)?,
                        r.get::<_, bool>(12)?,
                        r.get::<_, Option<String>>(13)?,
                        r.get::<_, Option<String>>(14)?,
                        stack,
                        r.get::<_, Option<String>>(16)?
                            .and_then(|j| serde_json::from_str(&j).ok()),
                        r.get::<_, String>(18)?,
                    ))
                },
            )
            .optional()?
        };
        let Some((
            summary,
            body,
            base_ref,
            head_ref,
            approximate,
            drift,
            sync_error,
            stack,
            review,
            created_at,
        )) = row
        else {
            return Ok(None);
        };
        Ok(Some(PrDetail {
            summary,
            body,
            base_ref,
            head_ref,
            versions: self.versions(key)?,
            comments: self.comments(key)?,
            stack,
            approximate,
            drift,
            sync_error,
            review,
            created_at,
        }))
    }

    /// Whether `thread` is the GraphQL ID of one of the PR's review
    /// threads, as of its last sync.
    pub fn has_thread(&self, key: &PrKey, thread: &str) -> Result<bool> {
        Ok(self
            .comments(key)?
            .iter()
            .any(|c| c.thread_id.as_deref() == Some(thread)))
    }

    /// The viewer's pending comments on the PR, as of its last sync.
    pub fn pending_comments(&self, key: &PrKey) -> Result<Vec<ReviewComment>> {
        let mut comments = self.comments(key)?;
        comments.retain(|c| c.pending);
        Ok(comments)
    }

    /// Whether `comment` is the GraphQL ID of one of the viewer's pending
    /// comments on the PR, as of its last sync.
    pub fn has_pending_comment(&self, key: &PrKey, comment: &str) -> Result<bool> {
        Ok(self
            .pending_comments(key)?
            .iter()
            .any(|c| c.node_id.as_deref() == Some(comment)))
    }

    fn comments(&self, key: &PrKey) -> Result<Vec<ReviewComment>> {
        let conn = self.conn();
        let mut stmt =
            conn.prepare("SELECT json FROM comments WHERE repo = ? AND number = ? ORDER BY id")?;
        let rows = stmt.query_map(params![key.repo, key.number], |r| r.get::<_, String>(0))?;
        rows.map(|json| Ok(serde_json::from_str(&json?)?)).collect()
    }

    /// Inserts the session, and a row for the PR it started from so the
    /// session's associated PRs list it.
    pub fn create_agent(&self, a: &AgentSession) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "INSERT INTO agents
                (id, backend, repo, pr_number, title, branch, worktree, base_sha, status,
                 cost, cost_unit, context_tokens, context_window, model, created_at, kind,
                 draft_id, handed_off_from, terminal_only)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            params![
                a.id,
                a.backend.as_str(),
                a.repo,
                a.pr,
                a.title,
                a.branch,
                a.worktree,
                a.base_sha,
                status_str(a.status),
                a.cost,
                a.cost_unit.as_str(),
                a.context_tokens,
                a.context_window,
                a.model,
                a.created_at,
                a.kind.as_str(),
                a.draft,
                a.handed_off_from,
                a.terminal_only
            ],
        )?;
        if let Some(number) = a.pr {
            tx.execute(
                "INSERT OR IGNORE INTO agent_prs (agent_id, repo, number, state)
                 VALUES (?, ?, ?, 'OPEN')",
                params![a.id, a.repo, number],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Every agent session, newest first. Sessions whose backend or cost
    /// unit this build doesn't know are left out with a warning.
    pub fn agents(&self) -> Result<Vec<AgentSession>> {
        Ok(self
            .agents_unchecked()?
            .into_iter()
            .filter_map(|(session, known)| {
                if !known {
                    tracing::warn!(
                        "agent {}: its backend or cost unit is unknown to this build",
                        session.id
                    );
                }
                known.then_some(session)
            })
            .collect())
    }

    /// The sessions associated with the PR `key`, oldest first: the
    /// interactive ones in its repository whose associated PRs include
    /// it, having started from it, joined it or opened it. Sessions whose backend
    /// or cost unit this build doesn't know are left out with a warning,
    /// like `agents` does.
    pub fn pr_agents(&self, key: &PrKey) -> Result<Vec<AgentSession>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents
             WHERE kind = 'interactive' AND repo = ?
               AND EXISTS
                   (SELECT 1 FROM agent_prs p
                    WHERE p.agent_id = agents.id AND p.repo = ? AND p.number = ?)
             ORDER BY created_at ASC, rowid"
        ))?;
        let rows = stmt.query_map(
            params![key.repo, key.repo, key.number],
            agent_from_row_unchecked,
        )?;
        Ok(rows
            .collect::<rusqlite::Result<Vec<_>>>()?
            .into_iter()
            .filter_map(|(session, known)| {
                if !known {
                    tracing::warn!(
                        "agent {}: its backend or cost unit is unknown to this build",
                        session.id
                    );
                }
                known.then_some(session)
            })
            .collect())
    }

    /// The sessions associated with each PR, as `pr_agents` has them, for
    /// every PR in an inbox's results that has any; PRs in key order,
    /// sessions oldest first. PRs no inbox lists are left out, so the list
    /// doesn't grow with every PR a session ever touched. Unlike
    /// `pr_agents`, sessions with a backend or cost unit this build doesn't
    /// know are kept: a dot doesn't run them.
    pub fn inbox_agents(&self) -> Result<Vec<PrAgentDots>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT p.repo, p.number, a.id, COALESCE(a.summary, a.title), a.status,
                    a.needs_input
             FROM agent_prs p JOIN agents a ON a.id = p.agent_id
             WHERE a.kind = 'interactive' AND a.repo = p.repo
               AND EXISTS
                   (SELECT 1 FROM inbox_prs i
                    WHERE i.repo = p.repo AND i.number = p.number)
             ORDER BY p.repo, p.number, a.created_at ASC, a.rowid",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                PrKey {
                    repo: r.get(0)?,
                    number: r.get(1)?,
                },
                AgentDot {
                    id: r.get(2)?,
                    name: r.get(3)?,
                    status: parse_status(&r.get::<_, String>(4)?),
                    needs_input: r.get(5)?,
                },
            ))
        })?;
        let mut out: Vec<PrAgentDots> = Vec::new();
        for row in rows {
            let (key, dot) = row?;
            match out.last_mut() {
                Some(last) if last.key == key => last.agents.push(dot),
                _ => out.push(PrAgentDots {
                    key,
                    agents: vec![dot],
                }),
            }
        }
        Ok(out)
    }

    /// Every agent session, newest first, with whether this build knows
    /// its backend and cost unit; unknown ones read as the defaults. Only
    /// for what doesn't run the session, like removing what it owns.
    pub fn agents_unchecked(&self) -> Result<Vec<(AgentSession, bool)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AGENT_COLUMNS} FROM agents ORDER BY created_at DESC, rowid DESC"
        ))?;
        let rows = stmt.query_map([], agent_from_row_unchecked)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The session; an error when its backend or cost unit is one this
    /// build doesn't know, e.g. one a newer grenadine wrote, rather than
    /// passing for another.
    pub fn agent(&self, id: &str) -> Result<Option<AgentSession>> {
        Ok(match self.agent_unchecked(id)? {
            Some((session, true)) => Some(session),
            Some((_, false)) => {
                bail!("agent {id}: its backend or cost unit is unknown to this build")
            }
            None => None,
        })
    }

    /// Stores a backend and cost unit that may be unknown to this build,
    /// like a newer grenadine would.
    #[cfg(test)]
    pub fn set_agent_backend_raw(&self, id: &str, backend: &str, cost_unit: &str) {
        self.conn()
            .execute(
                "UPDATE agents SET backend = ?, cost_unit = ? WHERE id = ?",
                params![backend, cost_unit, id],
            )
            .unwrap();
    }

    /// The session that started from the web draft `draft`, if one did.
    pub fn agent_by_draft(&self, draft: &str) -> Result<Option<AgentSession>> {
        Ok(
            match self
                .conn()
                .query_row(
                    &format!("SELECT {AGENT_COLUMNS} FROM agents WHERE draft_id = ?"),
                    [draft],
                    agent_from_row_unchecked,
                )
                .optional()?
            {
                Some((session, true)) => Some(session),
                Some((_, false)) => {
                    bail!(
                        "agent for draft {draft}: its backend or cost unit is unknown to this build"
                    )
                }
                None => None,
            },
        )
    }

    /// The session like `agents_unchecked` has it.
    pub fn agent_unchecked(&self, id: &str) -> Result<Option<(AgentSession, bool)>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {AGENT_COLUMNS} FROM agents WHERE id = ?"),
                [id],
                agent_from_row_unchecked,
            )
            .optional()?)
    }

    pub fn set_agent_status(&self, id: &str, status: AgentStatus) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET status = ? WHERE id = ?",
            params![status_str(status), id],
        )?;
        Ok(())
    }

    /// The backend's own session ID once it created the session, when
    /// later turns resume it.
    pub fn backend_session(&self, id: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT backend_session_id FROM agents WHERE id = ?",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten())
    }

    pub fn set_backend_session(&self, id: &str, backend_session_id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET backend_session_id = ? WHERE id = ?",
            params![backend_session_id, id],
        )?;
        Ok(())
    }

    pub fn add_agent_cost(&self, id: &str, cost: f64) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET cost = cost + ? WHERE id = ?",
            params![cost, id],
        )?;
        Ok(())
    }

    /// Records how full the context window is; `None` leaves a value
    /// unchanged.
    pub fn set_agent_usage(
        &self,
        id: &str,
        tokens: Option<u64>,
        window: Option<u64>,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET context_tokens = COALESCE(?, context_tokens),
                context_window = COALESCE(?, context_window) WHERE id = ?",
            params![tokens, window, id],
        )?;
        Ok(())
    }

    /// Records whether the session's last message asks the user for
    /// something. Returns whether that changed anything.
    /// Settles any check that is still running, too.
    pub fn set_agent_needs_input(&self, id: &str, needs_input: bool) -> Result<bool> {
        let conn = self.conn();
        conn.execute(
            "UPDATE agents SET needs_input_check = 0 WHERE id = ? AND needs_input_check",
            [id],
        )?;
        let changed = conn.execute(
            "UPDATE agents SET needs_input = ?1 WHERE id = ?2 AND needs_input != ?1",
            params![needs_input, id],
        )?;
        Ok(changed > 0)
    }

    /// Records whether a check of whether the session needs input is
    /// running.
    pub fn set_agent_needs_input_check(&self, id: &str, running: bool) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET needs_input_check = ? WHERE id = ?",
            params![running, id],
        )?;
        Ok(())
    }

    /// Marks the sessions whose check was still running when the server
    /// stopped as needing input, as a check that fails does: better to
    /// show a session that doesn't wait than to hide one that does.
    pub fn fail_open_needs_input_checks(&self) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET needs_input = 1, needs_input_check = 0 WHERE needs_input_check",
            [],
        )?;
        Ok(())
    }

    /// The last block of text the agent wrote since the session's last
    /// prompt or delivered hint, if it wrote any. A text from before a
    /// hint isn't the last message: the hint may have answered it.
    pub fn last_agent_text(&self, id: &str) -> Result<Option<String>> {
        let conn = self.conn();
        // Only the last text, prompt or delivered hint decides, so only
        // that row is read and parsed. Events are stored with their kind
        // as the only key.
        let event: Option<String> = conn
            .query_row(
                r#"SELECT event FROM agent_events WHERE agent_id = ?
                 AND (event LIKE '{"text":%' OR event LIKE '{"prompt":%'
                      OR event LIKE '{"hint_delivered":%')
                 ORDER BY seq DESC LIMIT 1"#,
                [id],
                |r| r.get(0),
            )
            .optional()?;
        let Some(event) = event else {
            return Ok(None);
        };
        Ok(match serde_json::from_str(&event)? {
            AgentEventKind::Text(text) => Some(text),
            _ => None,
        })
    }

    pub fn set_agent_summary(&self, id: &str, summary: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET summary = ? WHERE id = ?",
            params![summary, id],
        )?;
        Ok(())
    }

    pub fn set_agent_title(&self, id: &str, title: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET title = ? WHERE id = ?",
            params![title, id],
        )?;
        Ok(())
    }

    /// Whether the session's transcript has a prompt in it.
    pub fn agent_has_prompt(&self, id: &str) -> Result<bool> {
        self.agent_has_event(id, r#"{"prompt":%"#)
    }

    /// Whether one of the session's stored events matches `pattern`, a
    /// LIKE pattern on its JSON. Events are stored with their kind as the
    /// only key, so a prefix finds those of one kind.
    fn agent_has_event(&self, id: &str, pattern: &str) -> Result<bool> {
        Ok(self.conn().query_row(
            "SELECT EXISTS (SELECT 1 FROM agent_events WHERE agent_id = ? AND event LIKE ?)",
            params![id, pattern],
            |r| r.get(0),
        )?)
    }

    pub fn set_agent_model(&self, id: &str, model: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET model = ? WHERE id = ?",
            params![model, id],
        )?;
        Ok(())
    }

    /// Records the commands the session's backend listed, as the session's
    /// own and as the latest for its repository and backend. Automatic
    /// reviews only set their own: they run at their PRs' heads, whose
    /// skills needn't be the ones a new session gets.
    pub fn set_slash_commands(
        &self,
        id: &str,
        repo: &str,
        backend: AgentBackend,
        names: &[String],
        at: i64,
    ) -> Result<()> {
        let names = serde_json::to_string(names)?;
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute(
            "UPDATE agents SET slash_commands = ? WHERE id = ?",
            params![names, id],
        )?;
        tx.execute(
            "INSERT INTO slash_commands (repo, backend, names, updated_at)
             SELECT ?, ?, ?, ?
             WHERE NOT EXISTS (SELECT 1 FROM agents WHERE id = ? AND kind = 'auto_review')
             ON CONFLICT (repo, backend) DO UPDATE SET
                 names = excluded.names, updated_at = excluded.updated_at",
            params![repo, backend.as_str(), names, at, id],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// The commands the session's backend listed; `None` until it has.
    pub fn agent_slash_commands(&self, id: &str) -> Result<Option<Vec<String>>> {
        let names: Option<String> = self
            .conn()
            .query_row(
                "SELECT slash_commands FROM agents WHERE id = ?",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        Ok(names.and_then(|n| serde_json::from_str(&n).ok()))
    }

    /// The commands the latest `backend` session in `repo` listed; `None`
    /// when none has.
    pub fn repo_slash_commands(
        &self,
        repo: &str,
        backend: AgentBackend,
    ) -> Result<Option<Vec<String>>> {
        let names: Option<String> = self
            .conn()
            .query_row(
                "SELECT names FROM slash_commands WHERE repo = ? AND backend = ?",
                params![repo, backend.as_str()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(names.and_then(|n| serde_json::from_str(&n).ok()))
    }

    /// Adds a use of the command `name` by a prompt in `repo` at `at`.
    pub fn add_skill_use(&self, repo: &str, name: &str, at: i64) -> Result<()> {
        count_skill_use(&self.conn(), repo, name, Some(at))
    }

    /// `names` with how many of `repo`'s prompts started with each.
    pub fn with_uses(&self, repo: &str, names: Vec<String>) -> Result<Vec<SlashCommand>> {
        let conn = self.conn();
        let mut uses = conn.prepare("SELECT count FROM skill_uses WHERE repo = ? AND name = ?")?;
        names
            .into_iter()
            .map(|name| {
                let count: Option<u64> = uses
                    .query_row(params![repo, name], |r| r.get(0))
                    .optional()?;
                Ok(SlashCommand {
                    name,
                    uses: count.unwrap_or(0),
                })
            })
            .collect()
    }

    /// Records where wrapping up landed the session's work.
    pub fn set_agent_landed(&self, id: &str, landed: &Landed) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET landed = ? WHERE id = ?",
            params![serde_json::to_string(landed)?, id],
        )?;
        Ok(())
    }

    /// The PRs session `id` may push to, bottom of the stack first.
    pub fn associated_prs(&self, id: &str) -> Result<Vec<AssociatedPr>> {
        self.pushing_prs(id, "pushable")
    }

    /// Every PR `update_prs` ever knew session `id` by, also merged and
    /// closed ones it's done with.
    pub fn known_prs(&self, id: &str) -> Result<Vec<AssociatedPr>> {
        self.pushing_prs(id, "branch != ''")
    }

    fn pushing_prs(&self, id: &str, which: &str) -> Result<Vec<AssociatedPr>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT number, url, branch, opened, pushed, seen FROM agent_prs
             WHERE agent_id = ? AND {which} ORDER BY position, number"
        ))?;
        let rows = stmt.query_map([id], |r| {
            Ok(AssociatedPr {
                number: r.get(0)?,
                url: r.get(1)?,
                branch: r.get(2)?,
                opened: r.get(3)?,
                pushed: r.get(4)?,
                seen: r.get(5)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Associates session `id` with `prs` of `repo`, bottom first, the
    /// first one `from` places above the bottom of its stack. What was
    /// recorded about one of them is replaced.
    pub fn associate_prs(
        &self,
        id: &str,
        repo: &str,
        from: usize,
        prs: &[AssociatedPr],
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for (i, pr) in prs.iter().enumerate() {
            tx.execute(
                "INSERT INTO agent_prs
                     (agent_id, repo, number, state, pushable, position, url, branch, opened,
                      pushed, seen)
                 VALUES (?1, ?2, ?3, 'OPEN', 1, ?4, ?5, ?6, ?7, ?8, ?9)
                 ON CONFLICT (agent_id, repo, number) DO UPDATE SET
                     pushable = 1, position = ?4, url = ?5, branch = ?6, opened = ?7,
                     pushed = ?8, seen = ?9",
                params![
                    id,
                    repo,
                    pr.number,
                    (from + i) as i64,
                    pr.url,
                    pr.branch,
                    pr.opened,
                    pr.pushed,
                    pr.seen,
                ],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Has `update_prs` leave the PRs `numbers` alone from now on, which
    /// merged or were closed. They stay among the session's PRs.
    pub fn retire_prs(&self, id: &str, repo: &str, numbers: &[u64]) -> Result<()> {
        self.each_agent_pr("UPDATE agent_prs SET pushable = 0", id, repo, numbers)
    }

    /// Ends the session's association with the PRs `numbers`.
    pub fn dissociate_prs(&self, id: &str, repo: &str, numbers: &[u64]) -> Result<()> {
        self.each_agent_pr("DELETE FROM agent_prs", id, repo, numbers)
    }

    fn each_agent_pr(&self, sql: &str, id: &str, repo: &str, numbers: &[u64]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for number in numbers {
            tx.execute(
                &format!("{sql} WHERE agent_id = ? AND repo = ? AND number = ?"),
                params![id, repo, number],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Records that the session opened the PR `key`, which is in `state`,
    /// unless it's recorded already.
    pub fn add_agent_pr(&self, id: &str, key: &PrKey, state: &str) -> Result<()> {
        self.conn().execute(
            "INSERT OR IGNORE INTO agent_prs (agent_id, repo, number, state) VALUES (?, ?, ?, ?)",
            params![id, key.repo, key.number, state],
        )?;
        Ok(())
    }

    /// The PRs that sessions opened that a poll should look up: the open
    /// ones, ones no poll has titled yet, and closed ones that a session is
    /// still associated with, since they may be reopened.
    pub fn agent_prs_to_refresh(&self) -> Result<Vec<PrKey>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT DISTINCT repo, number FROM agent_prs
             WHERE state = 'OPEN' OR title IS NULL OR (pushable = 1 AND state = 'CLOSED')
             ORDER BY repo, number",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(PrKey {
                repo: r.get(0)?,
                number: r.get(1)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The PRs session `id` started from, joined or opened, as of the last
    /// poll.
    pub fn agent_pr_list(&self, id: &str) -> Result<Vec<AgentPr>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT repo, number, title, state, ci, conflicting, queued FROM agent_prs
             WHERE agent_id = ? ORDER BY repo, number",
        )?;
        let rows = stmt.query_map([id], |r| {
            let ci: Option<String> = r.get(4)?;
            Ok(AgentPr {
                key: PrKey {
                    repo: r.get(0)?,
                    number: r.get(1)?,
                },
                title: r.get(2)?,
                state: r.get(3)?,
                ci: ci.as_deref().and_then(parse_ci),
                conflicting: r.get(5)?,
                queued: r.get(6)?,
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records what a poll found for a PR that sessions opened: its
    /// state, title and the checks on its head, whether it sits in a
    /// merge queue, and whether it conflicts with its base; a `None`
    /// conflicting keeps what's recorded. Returns whether anything
    /// changed.
    pub fn set_agent_pr_state(
        &self,
        key: &PrKey,
        status: &crate::github::PrStatus,
    ) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE agent_prs SET state = ?1, title = ?4, ci = ?5,
                 conflicting = COALESCE(?6, conflicting), queued = ?7
             WHERE repo = ?2 AND number = ?3
               AND (state != ?1 OR title IS NOT ?4 OR ci IS NOT ?5
                    OR conflicting != COALESCE(?6, conflicting) OR queued != ?7)",
            params![
                status.state,
                key.repo,
                key.number,
                status.title,
                status.ci.map(ci_str),
                status.conflicting,
                status.queued,
            ],
        )? > 0)
    }

    /// Where the PRs of session `id` went at the last `update_prs`, for a
    /// new one once it has no open ones; `None` when it hasn't pushed since
    /// it was associated with its PRs, whose own base counts then.
    pub fn agent_pr_base(&self, id: &str) -> Result<Option<PrBase>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT pr_base_branch, pr_base_number, pr_base_sha FROM agents
                 WHERE id = ? AND pr_base_branch IS NOT NULL",
                [id],
                |r| {
                    Ok(PrBase {
                        branch: r.get(0)?,
                        number: r.get(1)?,
                        sha: r.get(2)?,
                    })
                },
            )
            .optional()?)
    }

    pub fn set_agent_pr_base(&self, id: &str, base: Option<&PrBase>) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET pr_base_branch = ?, pr_base_number = ?, pr_base_sha = ?
             WHERE id = ?",
            params![
                base.map(|b| &b.branch),
                base.and_then(|b| b.number),
                base.and_then(|b| b.sha.as_ref()),
                id
            ],
        )?;
        Ok(())
    }

    /// Moves the commit that the session's own work starts after.
    pub fn set_agent_base(&self, id: &str, base_sha: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET base_sha = ? WHERE id = ?",
            params![base_sha, id],
        )?;
        Ok(())
    }

    /// Returns false when there is no such session.
    pub fn delete_agent(&self, id: &str) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM agents WHERE id = ?", [id])?
            > 0)
    }

    /// Marks the sessions that were working when the server stopped as
    /// interrupted, since their Claude Code processes are gone.
    pub fn interrupt_agents(&self) -> Result<()> {
        self.conn().execute(
            "UPDATE agents SET status = ? WHERE status IN (?, ?, ?, ?)",
            params![
                status_str(AgentStatus::Interrupted),
                status_str(AgentStatus::Creating),
                status_str(AgentStatus::Running),
                status_str(AgentStatus::AwaitingApproval),
                status_str(AgentStatus::Background)
            ],
        )?;
        Ok(())
    }

    /// Ends the reviews whose sessions were working when the server
    /// stopped, as `interrupt_agents` does to the sessions.
    pub fn interrupt_auto_reviews(&self, now: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE auto_reviews SET state = 'failed', finished_at = ?,
                error = 'The server stopped during the review.'
             WHERE state = 'running'",
            [now],
        )?;
        Ok(())
    }

    /// Records a review of `key` at `head_oid` starting. Returns its id,
    /// or `None` when the PR already has a review queued or running.
    pub fn start_auto_review(
        &self,
        key: &PrKey,
        head_oid: &str,
        title: &str,
        url: &str,
        now: i64,
    ) -> Result<Option<i64>> {
        self.insert_auto_review(key, head_oid, title, url, "running", false, now)
    }

    /// Queues a review of `key` asked for from its page, at `head_oid`
    /// for now. A due review already queued for the PR becomes asked
    /// for instead, keeping its place in the queue, so that it may start
    /// while reviews pause. Returns the review's id, or `None` when the
    /// PR already has a review running or asked for.
    pub fn queue_auto_review(
        &self,
        key: &PrKey,
        head_oid: &str,
        title: &str,
        url: &str,
        now: i64,
    ) -> Result<Option<i64>> {
        if let Some(id) = self.insert_auto_review(key, head_oid, title, url, "queued", true, now)? {
            return Ok(Some(id));
        }
        Ok(self
            .conn()
            .query_row(
                "UPDATE auto_reviews SET manual = 1
                 WHERE repo = ? AND number = ? AND state = 'queued' AND manual = 0
                 RETURNING id",
                params![key.repo, key.number],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// Like `queue_auto_review`, for a review that the poller found due
    /// while every slot was taken.
    pub fn queue_due_auto_review(
        &self,
        key: &PrKey,
        head_oid: &str,
        title: &str,
        url: &str,
        now: i64,
    ) -> Result<Option<i64>> {
        self.insert_auto_review(key, head_oid, title, url, "queued", false, now)
    }

    #[allow(clippy::too_many_arguments)]
    fn insert_auto_review(
        &self,
        key: &PrKey,
        head_oid: &str,
        title: &str,
        url: &str,
        state: &str,
        manual: bool,
        now: i64,
    ) -> Result<Option<i64>> {
        let conn = self.conn();
        // The conflict is with auto_reviews_active.
        let n = conn.execute(
            "INSERT INTO auto_reviews (repo, number, head_oid, title, url, state, manual, started_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)
             ON CONFLICT DO NOTHING",
            params![key.repo, key.number, head_oid, title, url, state, manual, now],
        )?;
        Ok((n > 0).then(|| conn.last_insert_rowid()))
    }

    /// Records that `key` at `head_oid`, whose changes are taken from
    /// `base`, needs no review, since its changes are the same as at
    /// `same_as`, which was reviewed. Returns its id.
    #[allow(clippy::too_many_arguments)]
    pub fn skip_auto_review(
        &self,
        key: &PrKey,
        head_oid: &str,
        base: &str,
        title: &str,
        url: &str,
        same_as: &str,
        now: i64,
    ) -> Result<i64> {
        let conn = self.conn();
        conn.execute(
            "INSERT INTO auto_reviews (repo, number, head_oid, base, title, url, state,
                                       started_at, finished_at, same_as)
             VALUES (?, ?, ?, ?, ?, ?, 'skipped', ?, ?, ?)",
            params![
                key.repo, key.number, head_oid, base, title, url, now, now, same_as
            ],
        )?;
        Ok(conn.last_insert_rowid())
    }

    /// Records that the review `id` takes the PR's changes from `base`.
    pub fn set_auto_review_base(&self, id: i64, base: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE auto_reviews SET base = ? WHERE id = ?",
            params![base, id],
        )?;
        Ok(())
    }

    /// The merge-base the review `id` took the PR's changes from, if
    /// it's known.
    pub fn auto_review_base(&self, id: i64) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT base FROM auto_reviews WHERE id = ?", [id], |r| {
                r.get::<_, Option<String>>(0)
            })
            .optional()?
            .flatten())
    }

    /// The queued reviews, oldest first.
    pub fn queued_auto_reviews(&self) -> Result<Vec<AutoReviewEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AUTO_REVIEW_COLUMNS} WHERE r.state = 'queued' ORDER BY r.started_at, r.id"
        ))?;
        let rows = stmt.query_map([], auto_review_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Starts the queued review `id` at `head_oid`, the PR's head now.
    /// Returns whether it was still queued.
    pub fn begin_queued_auto_review(
        &self,
        id: i64,
        head_oid: &str,
        title: &str,
        url: &str,
        now: i64,
    ) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE auto_reviews SET state = 'running', head_oid = ?, title = ?, url = ?,
                started_at = ?
             WHERE id = ? AND state = 'queued'",
            params![head_oid, title, url, now, id],
        )? > 0)
    }

    /// Ends the queued review `id` as `state` before it started. Returns
    /// whether it was still queued.
    pub fn end_queued_auto_review(
        &self,
        id: i64,
        state: AutoReviewState,
        error: Option<&str>,
        now: i64,
    ) -> Result<bool> {
        Ok(self.conn().execute(
            "UPDATE auto_reviews SET state = ?, error = ?, finished_at = ?
             WHERE id = ? AND state = 'queued'",
            params![auto_review_state_str(state), error, now, id],
        )? > 0)
    }

    /// Drops the queued review `id` if nobody asked for it, so that its PR
    /// is due again. Returns whether it was dropped.
    pub fn drop_queued_due_auto_review(&self, id: i64) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM auto_reviews WHERE id = ? AND state = 'queued' AND manual = 0",
            [id],
        )? > 0)
    }

    /// The review `id`.
    pub fn auto_review(&self, id: i64) -> Result<Option<AutoReviewEntry>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {AUTO_REVIEW_COLUMNS} WHERE r.id = ?"),
                [id],
                auto_review_from_row,
            )
            .optional()?)
    }

    pub fn set_auto_review_session(&self, id: i64, agent_id: &str) -> Result<()> {
        self.conn().execute(
            "UPDATE auto_reviews SET agent_id = ? WHERE id = ?",
            params![agent_id, id],
        )?;
        Ok(())
    }

    /// Records how the review `id` ended, unless it already had.
    pub fn finish_auto_review(
        &self,
        id: i64,
        state: AutoReviewState,
        error: Option<&str>,
        now: i64,
    ) -> Result<()> {
        self.conn().execute(
            "UPDATE auto_reviews SET state = ?, error = ?, finished_at = ?
             WHERE id = ? AND state = 'running'",
            params![auto_review_state_str(state), error, now, id],
        )?;
        Ok(())
    }

    /// The review that session `agent_id` is doing, if it's doing one.
    pub fn auto_review_of(&self, agent_id: &str) -> Result<Option<AutoReviewEntry>> {
        Ok(self
            .conn()
            .query_row(
                &format!("SELECT {AUTO_REVIEW_COLUMNS} WHERE r.agent_id = ?"),
                [agent_id],
                auto_review_from_row,
            )
            .optional()?)
    }

    /// Cancels the review that session `agent_id` is doing, if it's still
    /// running, as the session is about to be deleted.
    pub fn cancel_auto_review(&self, agent_id: &str, now: i64) -> Result<()> {
        self.conn().execute(
            "UPDATE auto_reviews SET state = 'cancelled', finished_at = ?
             WHERE agent_id = ? AND state = 'running'",
            params![now, agent_id],
        )?;
        Ok(())
    }

    /// Detaches the review of `session` from it as the session is
    /// deleted, keeping the session's cost, the session as it is now and
    /// its transcript.
    pub fn auto_review_session_deleted(&self, session: &AgentSession) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        let saved = serde_json::to_string(session)?;
        tx.execute(
            "INSERT OR REPLACE INTO auto_review_events (review_id, seq, event, at)
             SELECT r.id, e.seq, e.event, e.at
             FROM agent_events e JOIN auto_reviews r ON r.agent_id = e.agent_id
             WHERE e.agent_id = ?",
            [&session.id],
        )?;
        tx.execute(
            "UPDATE auto_reviews SET
                cost = COALESCE((SELECT cost FROM agents WHERE id = ?1), cost),
                cost_unit = COALESCE((SELECT cost_unit FROM agents WHERE id = ?1), cost_unit),
                saved = ?2,
                agent_id = NULL
             WHERE agent_id = ?1",
            params![session.id, saved],
        )?;
        tx.commit()?;
        Ok(())
    }

    /// What the deleted session of review `id` was and said; `None` while
    /// the session exists, or when nothing of it was kept.
    pub fn auto_review_transcript(
        &self,
        id: i64,
    ) -> Result<Option<(AgentSession, Vec<AgentEvent>)>> {
        let conn = self.conn();
        let saved: Option<String> = conn
            .query_row(
                "SELECT saved FROM auto_reviews WHERE id = ? AND agent_id IS NULL",
                [id],
                |r| r.get(0),
            )
            .optional()?
            .flatten();
        let Some(saved) = saved else {
            return Ok(None);
        };
        // A copy saved before a field without a default was added to
        // `AgentSession` reads as nothing kept, rather than failing the
        // review's page.
        let session = match serde_json::from_str(&saved) {
            Ok(session) => session,
            Err(e) => {
                tracing::warn!("review {id}'s saved session doesn't parse: {e}");
                return Ok(None);
            }
        };
        let mut stmt = conn.prepare(
            "SELECT seq, event, at FROM auto_review_events WHERE review_id = ? ORDER BY seq",
        )?;
        let rows = stmt.query_map([id], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?;
        let mut events = Vec::new();
        for row in rows {
            let (seq, json, at) = row?;
            // Likewise an event of a kind this build doesn't know, since
            // a transcript with gaps could misstate what the review said.
            let kind = match serde_json::from_str(&json) {
                Ok(kind) => kind,
                Err(e) => {
                    tracing::warn!("review {id}'s saved event {seq} doesn't parse: {e}");
                    return Ok(None);
                }
            };
            events.push(AgentEvent {
                seq: Some(seq),
                at,
                kind,
            });
        }
        Ok(Some((session, events)))
    }

    /// Every review, newest first.
    pub fn auto_reviews(&self) -> Result<Vec<AutoReviewEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AUTO_REVIEW_COLUMNS} ORDER BY r.started_at DESC, r.id DESC"
        ))?;
        let rows = stmt.query_map([], auto_review_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// The reviews of `key`, newest first.
    pub fn auto_reviews_of(&self, key: &PrKey) -> Result<Vec<AutoReviewEntry>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(&format!(
            "SELECT {AUTO_REVIEW_COLUMNS} WHERE r.repo = ? AND r.number = ?
             ORDER BY r.started_at DESC, r.id DESC"
        ))?;
        let rows = stmt.query_map(params![key.repo, key.number], auto_review_from_row)?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Forgets the reviews that ended before `before` and whose sessions
    /// are gone. Returns whether there were any.
    pub fn prune_auto_reviews(&self, before: i64) -> Result<bool> {
        Ok(self.conn().execute(
            "DELETE FROM auto_reviews
             WHERE agent_id IS NULL AND finished_at IS NOT NULL AND finished_at < ?",
            [before],
        )? > 0)
    }

    /// When the PR was opened, as GitHub has it, once it synced.
    pub fn pr_created_at(&self, key: &PrKey) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT created_at FROM prs WHERE repo = ? AND number = ?",
                params![key.repo, key.number],
                |r| r.get(0),
            )
            .optional()?)
    }

    /// `author`'s PRs in `repo` that were open at their last sync, as
    /// (number, is_draft, head_oid), lowest number first.
    pub fn open_prs_by(&self, repo: &str, author: &str) -> Result<Vec<(u64, bool, String)>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT number, is_draft, head_oid FROM prs
             WHERE repo = ? AND author = ? AND state = 'OPEN' ORDER BY number",
        )?;
        let rows = stmt.query_map(params![repo, author], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Appends an event to a session's transcript and returns its `seq`.
    /// `at` is when the event was emitted, in Unix milliseconds.
    pub fn append_agent_event(&self, id: &str, kind: &AgentEventKind, at: i64) -> Result<u64> {
        let conn = self.conn();
        let seq: u64 = conn.query_row(
            "INSERT INTO agent_events (agent_id, seq, event, at)
             SELECT ?1, COALESCE(MAX(seq) + 1, 1), ?2, ?3 FROM agent_events WHERE agent_id = ?1
             RETURNING seq",
            params![id, serde_json::to_string(kind)?, at],
            |r| r.get(0),
        )?;
        Ok(seq)
    }

    /// Stores an image of a session's transcript under `image`, a new id.
    pub fn add_agent_image(&self, id: &str, image: &str, mime: &str, data: &[u8]) -> Result<()> {
        self.conn().execute(
            "INSERT INTO agent_images (id, agent_id, mime, data) VALUES (?, ?, ?, ?)",
            params![image, id, mime, data],
        )?;
        Ok(())
    }

    /// An image's MIME type and bytes.
    pub fn agent_image(&self, image: &str) -> Result<Option<(String, Vec<u8>)>> {
        Ok(self
            .conn()
            .query_row(
                "SELECT mime, data FROM agent_images WHERE id = ?",
                [image],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?)
    }

    /// A session's transcript in order.
    pub fn agent_events(&self, id: &str) -> Result<Vec<AgentEvent>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT seq, event, at FROM agent_events WHERE agent_id = ? ORDER BY seq")?;
        let rows = stmt.query_map([id], |r| {
            Ok((
                r.get::<_, u64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        })?;
        rows.map(|row| {
            let (seq, json, at) = row?;
            Ok(AgentEvent {
                seq: Some(seq),
                at,
                kind: serde_json::from_str(&json)?,
            })
        })
        .collect()
    }

    /// The permission requests and their resolutions in every session's
    /// transcript, by session id and in order.
    pub fn approval_events(&self) -> Result<Vec<(String, AgentEventKind)>> {
        let conn = self.conn();
        // Events are stored with their kind as the only key, so the prefix
        // finds these without parsing the others.
        let mut stmt = conn.prepare(
            r#"SELECT agent_id, event FROM agent_events
             WHERE event LIKE '{"approval\_%' ESCAPE '\'
             ORDER BY agent_id, seq"#,
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, json) = row?;
            Ok((id, serde_json::from_str(&json)?))
        })
        .collect()
    }

    /// The events of the hints the user steered turns with, in every
    /// session's transcript, by session id and in order: sent, then
    /// delivered or dropped.
    pub fn hint_events(&self) -> Result<Vec<(String, AgentEventKind)>> {
        let conn = self.conn();
        // As in `approval_events`.
        let mut stmt = conn.prepare(
            r#"SELECT agent_id, event FROM agent_events
             WHERE event LIKE '{"hint%'
             ORDER BY agent_id, seq"#,
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, json) = row?;
            Ok((id, serde_json::from_str(&json)?))
        })
        .collect()
    }

    /// The events of the handoffs the user asked for, in every session's
    /// transcript, by session id and in order: requested, proposed and
    /// failed.
    pub fn handoff_events(&self) -> Result<Vec<(String, AgentEventKind)>> {
        let conn = self.conn();
        // As in `approval_events`. `handed_off` doesn't match.
        let mut stmt = conn.prepare(
            r#"SELECT agent_id, event FROM agent_events
             WHERE event LIKE '{"handoff\_%' ESCAPE '\'
             ORDER BY agent_id, seq"#,
        )?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        rows.map(|row| {
            let (id, json) = row?;
            Ok((id, serde_json::from_str(&json)?))
        })
        .collect()
    }

    /// The cleanup items, newest first.
    pub fn cleanup_items(&self) -> Result<Vec<CleanupItem>> {
        let conn = self.conn();
        let mut stmt = conn.prepare(
            "SELECT id, repo, session_id, session_title, title, detail, created_at, handed_off_to, backend
             FROM cleanup_items ORDER BY created_at DESC, id",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(CleanupItem {
                id: r.get(0)?,
                repo: r.get(1)?,
                session_id: r.get(2)?,
                session_title: r.get(3)?,
                title: r.get(4)?,
                detail: r.get(5)?,
                created_at: r.get(6)?,
                handed_off_to: r.get(7)?,
                backend: AgentBackend::parse(&r.get::<_, String>(8)?).unwrap_or_default(),
            })
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    /// Records what `session` left behind, as `(title, detail)` pairs.
    pub fn add_cleanup_items(
        &self,
        session: &AgentSession,
        found: &[(String, String)],
        created_at: i64,
    ) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for (title, detail) in found {
            tx.execute(
                "INSERT INTO cleanup_items (repo, session_id, session_title, title, detail, created_at, backend)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
                params![session.repo, session.id, session.title, title, detail, created_at,
                        session.backend.as_str()],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Returns false when there is no such item.
    pub fn delete_cleanup_item(&self, id: i64) -> Result<bool> {
        Ok(self
            .conn()
            .execute("DELETE FROM cleanup_items WHERE id = ?", [id])?
            > 0)
    }

    pub fn set_cleanup_handed_off(&self, ids: &[i64], session_id: &str) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        for id in ids {
            tx.execute(
                "UPDATE cleanup_items SET handed_off_to = ? WHERE id = ?",
                params![session_id, id],
            )?;
        }
        tx.commit()?;
        Ok(())
    }
}

const AGENT_COLUMNS: &str = "id, backend, repo, pr_number, title, branch, worktree, base_sha, \
     status, created_at, cost, cost_unit, context_tokens, context_window, landed, model, summary, \
     (SELECT COUNT(*) FROM agent_prs p WHERE p.agent_id = agents.id AND p.state = 'MERGED'), \
     (SELECT COUNT(*) FROM agent_prs p WHERE p.agent_id = agents.id AND p.state != 'CLOSED'), \
     (SELECT COUNT(*) FROM agent_prs p WHERE p.agent_id = agents.id), \
     (SELECT COUNT(*) FROM agent_prs p \
      WHERE p.agent_id = agents.id AND p.state = 'OPEN' AND p.conflicting AND NOT p.queued), \
     (SELECT COUNT(*) FROM agent_prs p \
      WHERE p.agent_id = agents.id AND p.state = 'OPEN' AND NOT p.conflicting \
      AND NOT p.queued AND p.ci = 'failing'), \
     kind, draft_id, handed_off_from, terminal_only, needs_input";

/// The session in `r`, and whether this build knows its backend and cost
/// unit; unknown ones read as the defaults.
fn agent_from_row_unchecked(r: &rusqlite::Row) -> rusqlite::Result<(AgentSession, bool)> {
    let backend = AgentBackend::parse(&r.get::<_, String>(1)?);
    let cost_unit = CostUnit::parse(&r.get::<_, String>(11)?);
    let known = backend.is_some() && cost_unit.is_some();
    let session = AgentSession {
        id: r.get(0)?,
        backend: backend.unwrap_or_default(),
        repo: r.get(2)?,
        pr: r.get(3)?,
        title: r.get(4)?,
        branch: r.get(5)?,
        worktree: r.get(6)?,
        base_sha: r.get(7)?,
        status: parse_status(&r.get::<_, String>(8)?),
        created_at: r.get(9)?,
        cost: r.get(10)?,
        cost_unit: cost_unit.unwrap_or_default(),
        context_tokens: r.get(12)?,
        context_window: r.get(13)?,
        landed: r
            .get::<_, Option<String>>(14)?
            .and_then(|j| serde_json::from_str(&j).ok()),
        model: r.get(15)?,
        summary: r.get(16)?,
        prs: (r.get::<_, u32>(19)? > 0).then_some(AgentPrs {
            merged: r.get(17)?,
            total: r.get(18)?,
            conflicting: r.get(20)?,
            failing: r.get(21)?,
        }),
        // The listing looks at the worktree for these.
        unstaged: 0,
        kind: SessionKind::parse(&r.get::<_, String>(22)?),
        draft: r.get(23)?,
        handed_off_from: r.get(24)?,
        terminal_only: r.get(25)?,
        needs_input: r.get(26)?,
    };
    Ok((session, known))
}

const AUTO_REVIEW_COLUMNS: &str = "r.id, r.repo, r.number, r.title, r.url, r.head_oid, r.state, \
     r.agent_id, a.status, r.started_at, r.finished_at, COALESCE(a.cost, r.cost), \
     COALESCE(a.cost_unit, r.cost_unit), r.error, r.manual, r.same_as \
     FROM auto_reviews r LEFT JOIN agents a ON a.id = r.agent_id";

fn auto_review_from_row(r: &rusqlite::Row) -> rusqlite::Result<AutoReviewEntry> {
    Ok(AutoReviewEntry {
        id: r.get(0)?,
        key: PrKey {
            repo: r.get(1)?,
            number: r.get(2)?,
        },
        title: r.get(3)?,
        url: r.get(4)?,
        head_oid: r.get(5)?,
        state: parse_auto_review_state(&r.get::<_, String>(6)?),
        session: r.get(7)?,
        status: r.get::<_, Option<String>>(8)?.map(|s| parse_status(&s)),
        started_at: r.get(9)?,
        finished_at: r.get(10)?,
        cost: r.get(11)?,
        cost_unit: CostUnit::parse(&r.get::<_, String>(12)?).unwrap_or_default(),
        error: r.get(13)?,
        manual: r.get(14)?,
        same_as: r.get(15)?,
    })
}

fn auto_review_state_str(s: AutoReviewState) -> &'static str {
    match s {
        AutoReviewState::Queued => "queued",
        AutoReviewState::Running => "running",
        AutoReviewState::Posted => "posted",
        AutoReviewState::Unposted => "unposted",
        AutoReviewState::Failed => "failed",
        AutoReviewState::Cancelled => "cancelled",
        AutoReviewState::Skipped => "skipped",
    }
}

fn parse_auto_review_state(s: &str) -> AutoReviewState {
    match s {
        "queued" => AutoReviewState::Queued,
        "running" => AutoReviewState::Running,
        "posted" => AutoReviewState::Posted,
        "unposted" => AutoReviewState::Unposted,
        "cancelled" => AutoReviewState::Cancelled,
        "skipped" => AutoReviewState::Skipped,
        _ => AutoReviewState::Failed,
    }
}

fn status_str(s: AgentStatus) -> &'static str {
    match s {
        AgentStatus::Creating => "creating",
        AgentStatus::Idle => "idle",
        AgentStatus::Running => "running",
        AgentStatus::Background => "background",
        AgentStatus::AwaitingApproval => "awaiting_approval",
        AgentStatus::Interrupted => "interrupted",
        AgentStatus::Failed => "failed",
    }
}

fn parse_status(s: &str) -> AgentStatus {
    match s {
        "creating" => AgentStatus::Creating,
        "idle" => AgentStatus::Idle,
        "running" => AgentStatus::Running,
        "background" => AgentStatus::Background,
        "awaiting_approval" => AgentStatus::AwaitingApproval,
        "interrupted" => AgentStatus::Interrupted,
        _ => AgentStatus::Failed,
    }
}

/// A stack that no longer parses is treated like one that was never
/// fetched; the next sync replaces it.
fn parse_stack(json: Option<String>) -> Option<Stack> {
    serde_json::from_str(&json?).ok()
}

fn summary_from_row(
    r: &rusqlite::Row,
    synced: bool,
    sync_error: Option<String>,
    stack: Option<&Stack>,
    queued: bool,
) -> rusqlite::Result<PrSummary> {
    let number = r.get(1)?;
    Ok(PrSummary {
        key: PrKey {
            repo: r.get(0)?,
            number,
        },
        title: r.get(2)?,
        author: r.get(3)?,
        state: r.get(4)?,
        is_draft: r.get(5)?,
        updated_at: r.get(6)?,
        url: r.get(7)?,
        version_count: r.get(8)?,
        synced,
        sync_error,
        stack: stack.and_then(|s| s.summary(number)),
        threads: None,
        ci: None,
        review_decision: None,
        queued,
    })
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use grenadine_core::api::{
        Check, MergeInfo, MergeMethod, MergeState, RequestedReviewer, Review, ReviewState, Side,
        TeamRef,
    };

    use super::*;

    #[test]
    fn review_decisions_are_stored_like_in_prs_review() {
        for d in [
            ReviewDecision::Approved,
            ReviewDecision::ChangesRequested,
            ReviewDecision::ReviewRequired,
            ReviewDecision::Unknown,
        ] {
            assert_eq!(
                serde_json::to_string(&d).unwrap(),
                format!("\"{}\"", decision_str(d))
            );
            assert_eq!(parse_decision(&decision_str(d)), d);
        }
        assert_eq!(parse_decision("Later"), ReviewDecision::Unknown);
    }

    #[test]
    fn a_second_open_fails_until_the_first_closes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("grenadine.db");
        let db = Db::open(&path).unwrap();
        let err = Db::open(&path).err().unwrap();
        assert!(err.to_string().contains("another server"), "{err:#}");
        drop(db);
        // A process that another test spawns gets a copy of the lock's fd
        // and holds the lock until it execs, so the release can lag the drop.
        let deadline = Instant::now() + Duration::from_secs(5);
        while let Err(err) = Db::open(&path) {
            assert!(Instant::now() < deadline, "{err:#}");
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    fn hit(key: &PrKey) -> crate::github::Hit {
        crate::github::Hit {
            key: key.clone(),
            title: "hit title".into(),
            author: "ha".into(),
            state: "OPEN".into(),
            is_draft: false,
            queued: false,
            url: "hu".into(),
            updated_at: "2026-01-02T00:00:00Z".into(),
            head_oid: "h".into(),
            threads: ThreadCounts {
                resolved: 1,
                total: 3,
            },
            ci: Some(CiStatus::Failing),
            review_decision: Some(ReviewDecision::ChangesRequested),
            facts: Default::default(),
        }
    }

    fn meta(key: &PrKey) -> PrMeta {
        PrMeta {
            key: key.clone(),
            title: "t".into(),
            body: "b".into(),
            author: "a".into(),
            state: "OPEN".into(),
            is_draft: false,
            queued: false,
            url: "u".into(),
            created_at: "2026-01-01T00:00:00Z".into(),
            updated_at: "2026-01-02T00:00:00Z".into(),
            base_ref: "main".into(),
            head_ref: "pr".into(),
            head_oid: "h".into(),
            ci: None,
            review: None,
            review_error: None,
        }
    }

    #[test]
    fn default_inboxes() {
        let db = Db::in_memory();
        let inboxes = db.inboxes().unwrap();
        assert_eq!(inboxes.len(), crate::inboxes::DEFAULT_INBOXES.len());
        for (position, (inbox, default)) in inboxes
            .iter()
            .zip(crate::inboxes::DEFAULT_INBOXES.iter())
            .enumerate()
        {
            assert_eq!(
                (
                    inbox.name.as_str(),
                    inbox.filter.as_str(),
                    inbox.count_in_total,
                    inbox.sync_in_background
                ),
                (
                    default.name,
                    default.filter,
                    default.count_in_total,
                    default.sync_in_background
                )
            );
            assert_eq!(inbox.position, position as i64);
        }
    }

    #[test]
    fn inbox_crud() {
        let db = Db::in_memory();
        let edit = InboxEdit {
            name: "Mine".into(),
            filter: "label:x".into(),
            position: None,
            count_in_total: true,
            sync_in_background: true,
        };
        let id = db.create_inbox(&edit).unwrap();
        let inbox = db.inboxes().unwrap().pop().unwrap();
        assert_eq!((inbox.id, inbox.position), (id, 14));
        assert!(inbox.count_in_total);
        assert!(inbox.sync_in_background);
        assert!(
            db.update_inbox(
                id,
                &InboxEdit {
                    position: Some(-1),
                    sync_in_background: false,
                    ..edit
                }
            )
            .unwrap()
        );
        assert_eq!(db.inboxes().unwrap()[0].id, id);
        assert!(!db.inboxes().unwrap()[0].sync_in_background);
        assert!(db.delete_inbox(id).unwrap());
        assert!(!db.delete_inbox(id).unwrap());
    }

    #[test]
    fn sync_round_trip() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        db.set_inbox_results(1, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        // Listed, but not synced yet: the search's metadata shows.
        let prs = db.inbox_prs(1).unwrap();
        assert_eq!(prs.len(), 1);
        assert!(!prs[0].synced);
        assert_eq!(prs[0].title, "hit title");
        assert_eq!(prs[0].version_count, 0);
        assert_eq!(
            prs[0].threads,
            Some(ThreadCounts {
                resolved: 1,
                total: 3
            })
        );
        assert_eq!(prs[0].ci, Some(CiStatus::Failing));
        assert_eq!(
            prs[0].review_decision,
            Some(ReviewDecision::ChangesRequested)
        );

        let versions = vec![
            Version {
                number: 1,
                sha: "g".into(),
                merge_base: Some("m".into()),
                kind: VersionKind::Initial,
                pushed_at: None,
                pushed_by: None,
                pushed_by_is_guess: false,
                missing: false,
            },
            Version {
                number: 2,
                sha: "h".into(),
                merge_base: Some("m".into()),
                kind: VersionKind::Push,
                pushed_at: Some("2026-01-02T00:00:00+00:00".into()),
                pushed_by: Some(Person {
                    login: None,
                    name: Some("Git Author".into()),
                    avatar_url: None,
                }),
                pushed_by_is_guess: true,
                missing: false,
            },
        ];
        let comments = vec![ReviewComment {
            id: 3,
            in_reply_to: None,
            author: "r".into(),
            body: "nit".into(),
            path: "f".into(),
            original_commit: "h".into(),
            original_line: Some(1),
            original_start_line: None,
            line: Some(1),
            start_line: None,
            start_side: None,
            side: Side::Right,
            on_file: false,
            created_at: "c".into(),
            url: "u".into(),
            resolved: true,
            resolved_by: Some(Person {
                login: Some("o".into()),
                name: None,
                avatar_url: None,
            }),
            thread_id: Some("T3".into()),
            can_resolve: true,
            pending: false,
            node_id: None,
        }];
        // One of the viewer's pending comments, which only has a GraphQL ID.
        let mut comments = [comments.clone(), comments].concat();
        comments[1].id = 4;
        comments[1].thread_id = None;
        comments[1].pending = true;
        comments[1].node_id = Some("C4".into());
        let review = ReviewInfo {
            viewer: "me".into(),
            decision: Some(ReviewDecision::Approved),
            reviews: vec![Review {
                author: Person {
                    login: Some("o".into()),
                    name: None,
                    avatar_url: None,
                },
                state: ReviewState::Approved,
                body: String::new(),
                submitted_at: "s".into(),
                url: "u".into(),
                commit: None,
            }],
            requested: vec![RequestedReviewer::Team(TeamRef {
                name: "team".into(),
                slug: "team-slug".into(),
            })],
            can_edit_reviewers: false,
            comments: vec![],
            checks: vec![Check {
                name: "test".into(),
                status: Some(CiStatus::Passing),
                url: None,
            }],
            ci: Some(CiStatus::Passing),
            pending_review: None,
            can_update: true,
            merge: MergeInfo {
                conflicting: Some(false),
                state: MergeState::Clean,
                methods: vec![MergeMethod::Squash],
                default_method: Some(MergeMethod::Squash),
                delete_branch_on_merge: true,
                can_merge_as_admin: false,
                requires_conversation_resolution: false,
                stale_runs: vec![],
                queue: None,
                stack: None,
            },
        };
        let mut with_review = meta(&key);
        with_review.review = Some(review.clone());
        with_review.ci = Some(CiStatus::Running);
        db.store_sync(&with_review, &versions, &comments, None, false, None)
            .unwrap();
        let pr = db.pr(&key).unwrap().unwrap();
        assert_eq!(pr.versions, versions);
        assert_eq!(pr.comments, comments);
        assert!(db.has_thread(&key, "T3").unwrap());
        assert!(!db.has_thread(&key, "T4").unwrap());
        assert!(db.has_pending_comment(&key, "C4").unwrap());
        assert!(!db.has_pending_comment(&key, "C3").unwrap());
        assert_eq!(pr.review.as_ref(), Some(&review));
        assert_eq!(pr.summary.version_count, 2);
        assert_eq!(db.pr_title(&key).unwrap().as_deref(), Some("t"));
        assert!(db.inbox_prs(1).unwrap()[0].synced);
        // The sync's decision is fresher than the search's.
        assert_eq!(
            db.inbox_prs(1).unwrap()[0].review_decision,
            Some(ReviewDecision::Approved)
        );
        assert_eq!(
            db.sync_mark(&key).unwrap(),
            Some(SyncMark {
                updated_at: "2026-01-02T00:00:00Z".into(),
                head_oid: "h".into(),
                ci: Some(CiStatus::Running),
                checks_running: false,
                queued: Some(false),
            })
        );
        // The search reports something other than what GitHub said at the
        // sync, so it's newer.
        assert_eq!(db.inbox_prs(1).unwrap()[0].ci, Some(CiStatus::Failing));
        // Once they agree, the sync's state counts: unlike GitHub's, it
        // leaves out the runs that later runs superseded.
        let mut agreed = with_review.clone();
        agreed.ci = Some(CiStatus::Failing);
        db.store_sync(&agreed, &versions, &comments, None, false, None)
            .unwrap();
        assert_eq!(db.inbox_prs(1).unwrap()[0].ci, Some(CiStatus::Passing));
        agreed.review.as_mut().unwrap().ci = Some(CiStatus::Running);
        db.store_sync(&agreed, &versions, &comments, None, false, None)
            .unwrap();
        assert_eq!(db.inbox_prs(1).unwrap()[0].ci, Some(CiStatus::Running));
        assert!(db.sync_mark(&key).unwrap().unwrap().checks_running);
        db.store_sync(&with_review, &versions, &comments, None, false, None)
            .unwrap();

        // A sync that couldn't read the reviews keeps the stored ones and
        // says why.
        let mut failed = meta(&key);
        failed.review_error = Some("FORBIDDEN".into());
        db.store_sync(&failed, &versions, &[], None, false, Some(("a", "b")))
            .unwrap();
        let pr = db.pr(&key).unwrap().unwrap();
        assert!(pr.drift.is_some());
        assert!(pr.comments.is_empty());
        assert_eq!(pr.review, Some(review));
        assert_eq!(pr.sync_error.as_deref(), Some("FORBIDDEN"));
        assert_eq!(db.sync_mark(&key).unwrap().unwrap().ci, None);

        db.store_sync_error(&key, "boom").unwrap();
        assert_eq!(
            db.pr(&key).unwrap().unwrap().sync_error.as_deref(),
            Some("boom")
        );

        db.set_inbox_results(1, Err("bad filter"), None).unwrap();
        assert_eq!(db.inbox_error(1).unwrap().as_deref(), Some("bad filter"));
        assert_eq!(db.inbox_prs(1).unwrap().len(), 1);
    }

    #[test]
    fn sync_error_shows_on_a_never_synced_pr() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        db.set_inbox_results(1, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        db.store_sync_error(&key, "boom").unwrap();
        assert_eq!(
            db.inbox_prs(1).unwrap()[0].sync_error.as_deref(),
            Some("boom")
        );

        // Re-listing the same PR keeps the error.
        db.set_inbox_results(1, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        assert_eq!(
            db.inbox_prs(1).unwrap()[0].sync_error.as_deref(),
            Some("boom")
        );

        db.store_sync(&meta(&key), &[], &[], None, false, None)
            .unwrap();
        let pr = db.inbox_prs(1).unwrap().remove(0);
        assert!(pr.synced);
        assert_eq!(pr.sync_error, None);
        assert_eq!(db.pr_sync_error(&key).unwrap(), None);
    }

    #[test]
    fn sync_error_works_without_any_pr_row() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        // A PR that was requested directly and failed to sync is in no
        // inbox and has no prs row; its error is still kept.
        db.store_sync_error(&key, "boom").unwrap();
        assert_eq!(db.pr_sync_error(&key).unwrap().as_deref(), Some("boom"));
        db.store_sync_error(&key, "boom 2").unwrap();
        assert_eq!(db.pr_sync_error(&key).unwrap().as_deref(), Some("boom 2"));

        db.store_sync(&meta(&key), &[], &[], None, false, None)
            .unwrap();
        assert_eq!(db.pr_sync_error(&key).unwrap(), None);
    }

    #[test]
    fn stack_round_trip() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        db.set_inbox_results(1, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        db.store_sync(&meta(&key), &[], &[], None, false, None)
            .unwrap();
        assert_eq!(db.pr(&key).unwrap().unwrap().stack, None);

        let pr = |number, parent| grenadine_core::api::StackPr {
            number,
            title: "t".into(),
            state: "OPEN".into(),
            is_draft: false,
            url: "u".into(),
            updated_at: "u".into(),
            head_oid: "h".into(),
            parent,
            queued: false,
        };
        let stack = Stack {
            base_ref: "main".into(),
            prs: vec![pr(7, Some(6)), pr(6, None)],
            more_ancestors: false,
            more_descendants: false,
        };
        db.store_sync(&meta(&key), &[], &[], Some(&stack), false, None)
            .unwrap();
        // A sync that couldn't fetch the stack keeps the stored one.
        db.store_sync(&meta(&key), &[], &[], None, false, None)
            .unwrap();
        let detail = db.pr(&key).unwrap().unwrap();
        assert_eq!(detail.stack.as_ref(), Some(&stack));
        let summary = detail.summary.stack.unwrap();
        assert_eq!((summary.position, summary.length), (2, 2));
        assert_eq!(
            db.inbox_prs(1).unwrap()[0]
                .stack
                .as_ref()
                .map(|s| s.position),
            Some(2)
        );
    }

    #[test]
    fn in_background_inbox_respects_the_flag() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        assert!(!db.in_background_inbox(&key).unwrap());
        // Inbox 2 doesn't sync in background; inbox 1 does.
        db.set_inbox_results(2, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        assert!(!db.in_background_inbox(&key).unwrap());
        db.set_inbox_results(1, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        assert!(db.in_background_inbox(&key).unwrap());
        // A search that no longer reports the PR uncovers it again.
        db.set_inbox_results(1, Ok(&[]), None).unwrap();
        assert!(!db.in_background_inbox(&key).unwrap());
    }

    #[test]
    fn clears_drift_from_stale_heads() {
        let mut conn = Connection::open_in_memory().unwrap();
        let clear = MIGRATIONS
            .iter()
            .position(
                |m| matches!(m, Migration::Sql(sql) if sql.contains("UPDATE prs SET drift = NULL")),
            )
            .unwrap();
        migrate(&mut conn, clear).unwrap();
        for (number, old, new) in [
            (1, "v1=aaa, v2=bbb, v3=aaa", "v1=aaa, v2=bbb"),
            (2, "v1=aaa, v2=bbb", "v1=aaa, v2=ccc"),
            (3, "v1=aaa, v2=bbb, v3=ccc", "v1=aaa, v2=bbb"),
            // A recomputation that found no versions at all.
            (5, "v1=aaa", ""),
        ] {
            conn.execute(
                "INSERT INTO prs (repo, number, title, body, author, state, is_draft, url,
                                  created_at, updated_at, base_ref, head_ref, head_oid, drift)
                 VALUES ('o/n', ?, 't', 'b', 'au', 'OPEN', 0, 'u', 'c', 'u', 'main', 'pr', 'h',
                         'drifted')",
                [number],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO drift_log (repo, number, at, old, new) VALUES ('o/n', ?, 'now', ?, ?)",
                params![number, old, new],
            )
            .unwrap();
        }
        // A PR with a stale-head entry and a real one keeps its drift.
        conn.execute(
            "INSERT INTO drift_log (repo, number, at, old, new)
             VALUES ('o/n', 2, 'then', 'v1=aaa, v2=bbb, v3=aaa', 'v1=aaa, v2=bbb')",
            [],
        )
        .unwrap();
        // A PR without drift_log rows keeps its drift.
        conn.execute(
            "INSERT INTO prs (repo, number, title, body, author, state, is_draft, url,
                              created_at, updated_at, base_ref, head_ref, head_oid, drift)
             VALUES ('o/n', 4, 't', 'b', 'au', 'OPEN', 0, 'u', 'c', 'u', 'main', 'pr', 'h',
                     'drifted')",
            [],
        )
        .unwrap();
        migrate(&mut conn, MIGRATIONS.len()).unwrap();
        let drift = |number: u64| -> Option<String> {
            conn.query_row("SELECT drift FROM prs WHERE number = ?", [number], |r| {
                r.get(0)
            })
            .unwrap()
        };
        assert_eq!(drift(1), None);
        assert!(drift(2).is_some());
        assert!(drift(3).is_some());
        assert!(drift(4).is_some());
        assert!(drift(5).is_some());
        // The log itself stays.
        let logged: u64 = conn
            .query_row("SELECT COUNT(*) FROM drift_log", [], |r| r.get(0))
            .unwrap();
        assert_eq!(logged, 5);
    }

    #[test]
    fn migrates_a_v1_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        let Migration::Sql(sql) = MIGRATIONS[0] else {
            panic!("migration 1 is SQL")
        };
        conn.execute_batch(sql).unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        conn.pragma_update(None, "user_version", 1).unwrap();
        conn.execute(
            "INSERT INTO prs (repo, number, title, body, author, state, is_draft, url,
                              created_at, updated_at, base_ref, head_ref, head_oid)
             VALUES ('o/n', 7, 'old title', 'b', 'au', 'OPEN', 0, 'u', 'c', 'u', 'main', 'pr', 'h')",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO inbox_prs (inbox_id, repo, number, rank) VALUES (1, 'o/n', 7, 0)",
            [],
        )
        .unwrap();
        // Skip the inbox resets, which would replace the inboxes and
        // cascade away the inbox_prs row, but apply the rest that the
        // listing's query needs.
        migrate(&mut conn, 3).unwrap();
        conn.pragma_update(None, "user_version", 4).unwrap();
        let resets: Vec<usize> = (4..MIGRATIONS.len())
            .filter(|i| matches!(MIGRATIONS[*i], Migration::ResetInboxes))
            .collect();
        for reset in resets {
            migrate(&mut conn, reset).unwrap();
            conn.pragma_update(None, "user_version", reset + 1).unwrap();
        }
        migrate(&mut conn, MIGRATIONS.len()).unwrap();
        let db = Db {
            conn: Mutex::new(conn),
            _lock: None,
        };
        // Until the next poll rewrites the row, the listing takes the
        // fields from prs.
        let pr = &db.inbox_prs(1).unwrap()[0];
        assert_eq!(pr.title, "old title");
        assert_eq!(pr.author, "au");
        assert!(pr.synced);
    }

    #[test]
    fn repo_settings_round_trip() {
        let db = Db::in_memory();
        assert_eq!(db.repo_settings("o/n").unwrap(), RepoSettings::default());
        db.set_repo_settings("o/n", &RepoSettings::default())
            .unwrap();
        db.set_repo_settings("o/n", &RepoSettings::default())
            .unwrap();
        assert_eq!(db.repo_settings("o/n").unwrap(), RepoSettings::default());
        // Fields that a later version dropped are ignored.
        db.conn()
            .execute(
                "UPDATE repo_settings SET json = '{\"gone\": 1}' WHERE repo = 'o/n'",
                [],
            )
            .unwrap();
        assert_eq!(db.repo_settings("o/n").unwrap(), RepoSettings::default());
    }

    #[test]
    fn global_settings_round_trip() {
        use grenadine_core::api::ApprovePrPushes;
        let db = Db::in_memory();
        assert_eq!(db.global_settings().unwrap(), GlobalSettings::default());
        for approve_pr_pushes in [ApprovePrPushes::NeverAsk, ApprovePrPushes::UnlessMine] {
            let settings = GlobalSettings { approve_pr_pushes };
            db.set_global_settings(&settings).unwrap();
            assert_eq!(db.global_settings().unwrap(), settings);
        }
        // Fields that a later version dropped are ignored.
        db.conn()
            .execute("UPDATE global_settings SET json = '{\"gone\": 1}'", [])
            .unwrap();
        assert_eq!(db.global_settings().unwrap(), GlobalSettings::default());
    }

    #[test]
    fn users_cache() {
        let db = Db::in_memory();
        let logins = ["alice".to_owned(), "bot[bot]".to_owned()];
        assert!(db.cached_users(&logins, 0).unwrap().is_empty());

        let found = BTreeMap::from([(
            "alice".to_owned(),
            Person {
                login: Some("alice".into()),
                name: Some("Alice A.".into()),
                avatar_url: Some("https://a".into()),
            },
        )]);
        db.store_users(&logins, &found, 100).unwrap();
        let cached = db.cached_users(&logins, 100).unwrap();
        assert_eq!(cached.get("alice"), Some(&found.get("alice").cloned()));
        // A login that isn't a user is cached as such.
        assert_eq!(cached.get("bot[bot]"), Some(&None));
        // Entries fetched before `since` are stale.
        assert!(db.cached_users(&logins, 101).unwrap().is_empty());
    }

    fn associated(number: u64) -> AssociatedPr {
        AssociatedPr {
            number,
            url: "u".into(),
            branch: format!("b{number}"),
            opened: false,
            pushed: false,
            seen: Some(format!("{number:040}")),
        }
    }

    /// Two sessions are associated with a PR side by side; one that
    /// leaves it doesn't take it from the other, and a retired PR stays
    /// among the session's PRs.
    #[test]
    fn associates_sessions_with_prs() {
        let db = Db::in_memory();
        for id in ["a", "b"] {
            db.create_agent(&AgentSession::fixture(id, "o/n")).unwrap();
        }
        let prs = [associated(5), associated(4)];
        db.associate_prs("a", "o/n", 0, &prs).unwrap();
        db.associate_prs("b", "o/n", 0, &prs[1..]).unwrap();
        // In the order given, not by number.
        assert_eq!(db.associated_prs("a").unwrap(), prs);

        db.dissociate_prs("a", "o/n", &[4]).unwrap();
        assert_eq!(db.associated_prs("a").unwrap(), prs[..1]);
        assert_eq!(db.agent_pr_list("a").unwrap().len(), 1);
        assert_eq!(db.associated_prs("b").unwrap(), prs[1..]);

        db.retire_prs("b", "o/n", &[4]).unwrap();
        assert!(db.associated_prs("b").unwrap().is_empty());
        assert_eq!(db.known_prs("b").unwrap(), prs[1..]);
        assert_eq!(db.agent_pr_list("b").unwrap().len(), 1);
    }

    /// Sessions from before associations keep the PRs they managed and
    /// the one they started from, and get back the ones another session
    /// took over.
    #[test]
    fn migrates_managed_prs() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let associate = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::AssociatePrs))
            .unwrap();
        migrate(&mut conn, associate).unwrap();
        // 'opener' opened #40 and #41 at 1000; 'taker' started from #40
        // and took both; 'starter' started from #40 and pushed nothing.
        let taken = format!(
            r#"{{"stack":{{"prs":[
                {{"number":40,"url":"u40","branch":"pr-a"}},
                {{"number":41,"url":"u41","branch":"pr-b","lease":"{}"}}]}}}}"#,
            "4".repeat(40)
        );
        for (id, pr, landed) in [
            ("opener", None, None),
            ("taker", Some(40), Some(taken.as_str())),
            ("starter", Some(40), None),
        ] {
            conn.execute(
                "INSERT INTO agents
                    (id, repo, pr_number, title, branch, worktree, base_sha, status, created_at,
                     landed)
                 VALUES (?, 'o/n', ?, 't', 'b', '/w', 's', 'idle', 1000, ?)",
                params![id, pr, landed],
            )
            .unwrap();
        }
        for (id, number) in [
            ("opener", 40),
            ("opener", 41),
            // Opened with gh, and not managed.
            ("opener", 50),
            ("taker", 40),
            ("taker", 41),
            ("starter", 40),
        ] {
            conn.execute(
                "INSERT INTO agent_prs (agent_id, repo, number, state)
                 VALUES (?, 'o/n', ?, 'OPEN')",
                params![id, number],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO agent_events (agent_id, seq, event) VALUES ('opener', 1, ?)",
            [r#"{"landed":{"pull_request":{"number":40,"url":"u40","branch":"pr-a"}}}"#],
        )
        .unwrap();
        let db = Db {
            conn: Mutex::new(conn),
            _lock: None,
        };
        for (number, branch) in [(40, "pr-a"), (41, "pr-b"), (50, "gh")] {
            db.store_sync(
                &PrMeta {
                    url: format!("u{number}"),
                    head_ref: branch.into(),
                    created_at: "1970-01-01T01:00:00Z".into(),
                    ..meta(&PrKey {
                        repo: "o/n".into(),
                        number,
                    })
                },
                &[],
                &[],
                None,
                false,
                None,
            )
            .unwrap();
        }
        migrate(&mut db.conn(), MIGRATIONS.len()).unwrap();

        let pr = |number: u64, branch: &str| AssociatedPr {
            url: format!("u{number}"),
            branch: branch.into(),
            seen: None,
            ..associated(number)
        };
        assert_eq!(
            db.associated_prs("opener").unwrap(),
            [
                AssociatedPr {
                    opened: true,
                    pushed: true,
                    ..pr(40, "pr-a")
                },
                AssociatedPr {
                    opened: true,
                    pushed: true,
                    ..pr(41, "pr-b")
                },
            ]
        );
        assert_eq!(
            db.associated_prs("taker").unwrap(),
            [
                AssociatedPr {
                    pushed: true,
                    ..pr(40, "pr-a")
                },
                AssociatedPr {
                    seen: Some("4".repeat(40)),
                    ..pr(41, "pr-b")
                },
            ]
        );
        assert_eq!(db.associated_prs("starter").unwrap(), [pr(40, "pr-a")]);
    }

    /// Rows landed before pull requests recorded their branches still
    /// load, with the branch empty for the caller to fall back on.
    #[test]
    fn landed_stored_before_branches_load() {
        let db = Db::in_memory();
        db.create_agent(&agent("a", AgentStatus::Running)).unwrap();
        db.conn()
            .execute(
                "UPDATE agents SET landed = ? WHERE id = 'a'",
                [r#"{"pull_request":{"number":3,"url":"https://github.com/o/n/pull/3"}}"#],
            )
            .unwrap();
        let landed = db.agent("a").unwrap().unwrap().landed.unwrap();
        let [pr] = &landed.prs()[..] else {
            panic!("{landed:?}")
        };
        assert_eq!((pr.number, pr.branch.as_str()), (3, ""));

        db.conn()
            .execute(
                "UPDATE agents SET landed = ? WHERE id = 'a'",
                [r#"{"stack":{"prs":[{"number":3,"url":"u"},{"number":4,"url":"v"}]}}"#],
            )
            .unwrap();
        let landed = db.agent("a").unwrap().unwrap().landed.unwrap();
        let branches: Vec<_> = landed.prs().iter().map(|pr| pr.branch.clone()).collect();
        assert_eq!(branches, ["", ""]);
    }

    #[test]
    fn comments_stored_before_resolved_existed_load() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        db.store_sync(&meta(&key), &[], &[], None, false, None)
            .unwrap();
        db.conn()
            .execute(
                "INSERT INTO comments (repo, number, id, json) VALUES ('o/n', 7, 1, ?)",
                [
                    r#"{"id":1,"in_reply_to":null,"author":"a","body":"b","path":"f",
                     "original_commit":"h","original_line":1,"original_start_line":null,
                     "line":1,"start_line":null,"side":"Right","on_file":false,
                     "created_at":"c","url":"u"}"#,
                ],
            )
            .unwrap();
        let pr = db.pr(&key).unwrap().unwrap();
        assert!(!pr.comments[0].resolved);
        assert!(pr.comments[0].resolved_by.is_none());
    }

    #[test]
    fn truncation_round_trip() {
        use grenadine_core::api::Truncation;
        let db = Db::in_memory();
        assert_eq!(db.inbox_truncation(1).unwrap(), None);
        let t = Truncation {
            fetched: 100,
            found: 250,
        };
        db.set_inbox_results(1, Ok(&[]), Some(t)).unwrap();
        assert_eq!(db.inbox_truncation(1).unwrap(), Some(t));
        // A failed search keeps the truncation, like the rows.
        db.set_inbox_results(1, Err("boom"), None).unwrap();
        assert_eq!(db.inbox_truncation(1).unwrap(), Some(t));
        // A complete search clears it.
        db.set_inbox_results(1, Ok(&[]), None).unwrap();
        assert_eq!(db.inbox_truncation(1).unwrap(), None);
    }

    /// The index of the last migration that resets the inboxes.
    fn last_reset() -> usize {
        MIGRATIONS
            .iter()
            .rposition(|m| matches!(m, Migration::ResetInboxes))
            .unwrap()
    }

    #[test]
    fn reset_inboxes_on_an_old_database() {
        // A database from before the count_in_total migration picks up
        // the new defaults, flags included.
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        migrate(&mut conn, last_reset() - 1).unwrap();
        let db = Db::init(conn, None).unwrap();
        let inboxes = db.inboxes().unwrap();
        assert_eq!(inboxes.len(), crate::inboxes::DEFAULT_INBOXES.len());
        for (inbox, default) in inboxes.iter().zip(crate::inboxes::DEFAULT_INBOXES.iter()) {
            assert_eq!(
                (
                    inbox.name.as_str(),
                    inbox.filter.as_str(),
                    inbox.count_in_total,
                    inbox.sync_in_background
                ),
                (
                    default.name,
                    default.filter,
                    default.count_in_total,
                    default.sync_in_background
                )
            );
        }
    }

    #[test]
    fn searched_at_tracks_search_attempts() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        // A search stamps its inbox; a failed search leaves the stamp.
        assert_eq!(db.inbox_searched_at(2).unwrap(), None);
        db.set_inbox_results(2, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        let at = db.inbox_searched_at(2).unwrap().unwrap();
        db.set_inbox_results(2, Err("x"), None).unwrap();
        assert_eq!(db.inbox_searched_at(2).unwrap(), Some(at));
    }

    #[test]
    fn searched_at_migrates_an_old_database() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let searched_at = MIGRATIONS
            .iter()
            .position(
                |m| matches!(m, Migration::Sql(sql) if sql.contains("ADD COLUMN searched_at")),
            )
            .unwrap();
        migrate(&mut conn, searched_at).unwrap();
        let db = Db::init(conn, None).unwrap();
        assert_eq!(db.inbox_searched_at(1).unwrap(), None);
    }

    /// The sync_in_background migration sets the flag on the defaults
    /// that have it and still match one, name and filter; an edited
    /// default keeps it off.
    #[test]
    fn background_defaults_migration() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let target = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::BackgroundDefaults))
            .unwrap();
        migrate(&mut conn, target).unwrap();
        conn.execute(
            "UPDATE inboxes SET filter = 'custom' WHERE name = 'Approved'",
            [],
        )
        .unwrap();
        let db = Db::init(conn, None).unwrap();
        for inbox in db.inboxes().unwrap() {
            let default = crate::inboxes::DEFAULT_INBOXES
                .iter()
                .find(|d| d.name == inbox.name)
                .unwrap();
            let expected = default.sync_in_background && inbox.filter == default.filter;
            assert_eq!(inbox.sync_in_background, expected, "{}", inbox.name);
        }
    }

    #[test]
    fn migration_4_replaces_inboxes() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        migrate(&mut conn, 3).unwrap();
        conn.execute(
            "INSERT INTO inboxes (name, filter, position) VALUES ('Custom', 'label:x', 9)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO inbox_prs (inbox_id, repo, number, rank) VALUES (1, 'o/n', 7, 0)",
            [],
        )
        .unwrap();
        let db = Db::init(conn, None).unwrap();
        let inboxes = db.inboxes().unwrap();
        assert_eq!(inboxes.len(), crate::inboxes::DEFAULT_INBOXES.len());
        for (inbox, default) in inboxes.iter().zip(crate::inboxes::DEFAULT_INBOXES.iter()) {
            assert_eq!(
                (
                    inbox.name.as_str(),
                    inbox.filter.as_str(),
                    inbox.count_in_total,
                    inbox.sync_in_background
                ),
                (
                    default.name,
                    default.filter,
                    default.count_in_total,
                    default.sync_in_background
                )
            );
        }
        let listed: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM inbox_prs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(listed, 0);
    }

    /// The backends migration moves `started` to `backend_session_id`
    /// and renames `cost_usd`, keeping the rows' data.
    #[test]
    fn migrates_agents_to_backends() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        // Stop before the backends migration, which moves `started`.
        let backends = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::Sql(sql) if sql.contains("DROP COLUMN started")))
            .unwrap();
        migrate(&mut conn, backends).unwrap();
        for (id, started) in [("started", 1), ("fresh", 0)] {
            conn.execute(
                "INSERT INTO agents (id, repo, title, branch, worktree, base_sha, status,
                                     started, cost_usd, created_at)
                 VALUES (?, 'o/n', 't', 'b', '/w', 's', 'idle', ?, 1.5, 0)",
                params![id, started],
            )
            .unwrap();
        }
        conn.execute(
            "INSERT INTO cleanup_items (repo, session_id, session_title, title, detail, created_at)
             VALUES ('o/n', 's', 't', 'x', 'd', 0)",
            [],
        )
        .unwrap();
        let db = Db::init(conn, None).unwrap();
        assert_eq!(db.cleanup_items().unwrap()[0].backend, AgentBackend::Claude);
        let started = db.agent("started").unwrap().unwrap();
        assert_eq!(started.backend, AgentBackend::Claude);
        assert_eq!(started.cost, 1.5);
        assert_eq!(started.cost_unit, CostUnit::Usd);
        assert_eq!(
            db.backend_session("started").unwrap().as_deref(),
            Some("started")
        );
        assert_eq!(db.backend_session("fresh").unwrap(), None);
    }

    #[test]
    fn migrates_auto_reviews_to_one_active_review_per_pr() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let active = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::Sql(sql) if sql.contains("auto_reviews_active")))
            .unwrap();
        migrate(&mut conn, active).unwrap();
        // Two running reviews of #2, which the new index can't take.
        for (id, head, state) in [(1, "a", "posted"), (2, "b", "running"), (3, "c", "running")] {
            conn.execute(
                "INSERT INTO auto_reviews (id, repo, number, head_oid, title, url, state,
                                           started_at, cost)
                 VALUES (?, 'o/n', 2, ?, 't', 'u', ?, 5, 0.5)",
                params![id, head, state],
            )
            .unwrap();
        }
        let db = Db::init(conn, None).unwrap();
        let key = PrKey {
            repo: "o/n".into(),
            number: 2,
        };
        let all = db.auto_reviews_of(&key).unwrap();
        let states: Vec<_> = all.iter().map(|r| (r.id, r.state, r.manual)).collect();
        assert_eq!(
            states,
            [
                (3, AutoReviewState::Running, false),
                (2, AutoReviewState::Failed, false),
                (1, AutoReviewState::Posted, false),
            ]
        );
        assert!(all.iter().all(|r| r.cost == 0.5));
        // Their sessions went before transcripts were kept.
        assert_eq!(db.auto_review_transcript(1).unwrap(), None);
        assert_eq!(db.queue_auto_review(&key, "a", "t", "u", 6).unwrap(), None);
        db.finish_auto_review(3, AutoReviewState::Posted, None, 7)
            .unwrap();
        // The commit reviewed before can be reviewed again.
        assert!(
            db.queue_auto_review(&key, "a", "t", "u", 8)
                .unwrap()
                .is_some()
        );
    }

    fn agent(id: &str, status: AgentStatus) -> AgentSession {
        AgentSession {
            pr: Some(7),
            title: "t".into(),
            branch: "b".into(),
            worktree: "/w".into(),
            base_sha: "s".into(),
            status,
            created_at: 1,
            ..AgentSession::fixture(id, "o/n")
        }
    }

    /// A review's deleted session leaves what it was and said on the
    /// review, until the review is pruned.
    #[test]
    fn a_deleted_review_session_keeps_its_transcript() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        let review = db
            .start_auto_review(&key, "a", "t", "u", 1)
            .unwrap()
            .unwrap();
        let session = AgentSession {
            kind: SessionKind::AutoReview,
            title: "Review #7: t".into(),
            ..agent("r", AgentStatus::Idle)
        };
        db.create_agent(&session).unwrap();
        db.set_auto_review_session(review, "r").unwrap();
        db.append_agent_event("r", &AgentEventKind::Prompt("Review it".into()), 1_000)
            .unwrap();
        db.append_agent_event("r", &AgentEventKind::Error("e".into()), 2_000)
            .unwrap();
        // Nothing's kept while the session is there.
        assert_eq!(db.auto_review_transcript(review).unwrap(), None);

        db.auto_review_session_deleted(&session).unwrap();
        db.delete_agent("r").unwrap();
        let (saved, events) = db.auto_review_transcript(review).unwrap().unwrap();
        assert_eq!(saved, session);
        let kept: Vec<_> = events
            .iter()
            .map(|e| (e.seq, e.at, e.kind.clone()))
            .collect();
        assert_eq!(
            kept,
            [
                (
                    Some(1),
                    Some(1_000),
                    AgentEventKind::Prompt("Review it".into())
                ),
                (Some(2), Some(2_000), AgentEventKind::Error("e".into())),
            ]
        );
        assert_eq!(db.auto_review(review).unwrap().unwrap().session, None);

        // A copy this build can't read, e.g. saved before a field without
        // a default was added, reads as not kept.
        db.conn()
            .execute(
                "UPDATE auto_reviews SET saved = '{\"id\": \"r\"}' WHERE id = ?",
                [review],
            )
            .unwrap();
        assert_eq!(db.auto_review_transcript(review).unwrap(), None);
        // So does one with an event it can't read.
        db.conn()
            .execute(
                "UPDATE auto_reviews SET saved = ? WHERE id = ?",
                params![serde_json::to_string(&session).unwrap(), review],
            )
            .unwrap();
        assert!(db.auto_review_transcript(review).unwrap().is_some());
        db.conn()
            .execute(
                "UPDATE auto_review_events SET event = '{\"gone\": 1}'
                 WHERE review_id = ? AND seq = 2",
                [review],
            )
            .unwrap();
        assert_eq!(db.auto_review_transcript(review).unwrap(), None);

        // Pruning the review takes its transcript with it.
        db.finish_auto_review(review, AutoReviewState::Posted, None, 2)
            .unwrap();
        assert!(db.prune_auto_reviews(3).unwrap());
        let left: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM auto_review_events", [], |r| r.get(0))
            .unwrap();
        assert_eq!(left, 0);
        assert_eq!(db.auto_review_transcript(review).unwrap(), None);
    }

    /// A row whose backend or cost unit this build doesn't know fails to
    /// load instead of passing for Claude's or USD, and the listing leaves
    /// it out.
    #[test]
    fn unknown_backends_fail_to_load() {
        let db = Db::in_memory();
        db.create_agent(&agent("a", AgentStatus::Idle)).unwrap();
        db.create_agent(&agent("b", AgentStatus::Idle)).unwrap();
        db.set_agent_backend_raw("a", "hal", "usd");
        db.set_agent_backend_raw("b", "claude", "gold");
        db.create_agent(&agent("c", AgentStatus::Idle)).unwrap();
        for id in ["a", "b"] {
            let e = db.agent(id).unwrap_err();
            assert!(format!("{e:#}").contains("unknown to this build"), "{e:#}");
            let (session, known) = db.agent_unchecked(id).unwrap().unwrap();
            assert_eq!((session.id.as_str(), known), (id, false));
        }
        let listed: Vec<_> = db.agents().unwrap().into_iter().map(|s| s.id).collect();
        assert_eq!(listed, ["c"]);
        assert_eq!(db.agents_unchecked().unwrap().len(), 3);
    }

    /// The draft a session started from finds it back, and only one
    /// session can claim a draft.
    #[test]
    fn agent_by_draft_round_trip() {
        let db = Db::in_memory();
        let mut a = AgentSession {
            pr: None,
            ..agent("a", AgentStatus::Idle)
        };
        a.draft = Some("d1".into());
        a.terminal_only = true;
        db.create_agent(&a).unwrap();
        db.create_agent(&agent("b", AgentStatus::Idle)).unwrap();
        assert_eq!(db.agent_by_draft("d1").unwrap(), Some(a));
        assert_eq!(db.agent_by_draft("x").unwrap(), None);
        assert_eq!(db.agent("a").unwrap().unwrap().draft.as_deref(), Some("d1"));
        let mut dup = agent("c", AgentStatus::Idle);
        dup.draft = Some("d1".into());
        assert!(db.create_agent(&dup).is_err());
    }

    /// Whether a session needs input is kept, and its last message is
    /// the agent's last text since the last prompt.
    #[test]
    fn needs_input_and_last_text_round_trip() {
        let db = Db::in_memory();
        let a = AgentSession {
            pr: None,
            ..agent("a", AgentStatus::Idle)
        };
        db.create_agent(&a).unwrap();
        assert!(!db.agent("a").unwrap().unwrap().needs_input);
        assert!(db.set_agent_needs_input("a", true).unwrap());
        assert!(!db.set_agent_needs_input("a", true).unwrap());
        assert!(db.agent("a").unwrap().unwrap().needs_input);
        assert!(db.set_agent_needs_input("a", false).unwrap());
        assert!(!db.agent("a").unwrap().unwrap().needs_input);
        assert!(!db.set_agent_needs_input("missing", true).unwrap());

        // A check the server stopped during marks the session once it's
        // back; setting the mark settles a check.
        db.set_agent_needs_input_check("a", true).unwrap();
        db.fail_open_needs_input_checks().unwrap();
        assert!(db.agent("a").unwrap().unwrap().needs_input);
        assert!(db.set_agent_needs_input("a", false).unwrap());
        db.set_agent_needs_input_check("a", true).unwrap();
        db.set_agent_needs_input("a", false).unwrap();
        db.fail_open_needs_input_checks().unwrap();
        assert!(!db.agent("a").unwrap().unwrap().needs_input);

        assert_eq!(db.last_agent_text("a").unwrap(), None);
        let add = |kind| db.append_agent_event("a", &kind, 0).unwrap();
        add(AgentEventKind::Prompt("go".into()));
        add(AgentEventKind::Text("First".into()));
        add(AgentEventKind::Text("Second".into()));
        add(AgentEventKind::Thinking("Hm".into()));
        assert_eq!(db.last_agent_text("a").unwrap().as_deref(), Some("Second"));
        // A turn that wrote nothing has no last message.
        add(AgentEventKind::Prompt("again".into()));
        assert_eq!(db.last_agent_text("a").unwrap(), None);
        // Nor does one whose text came only before a delivered hint; a
        // dropped hint never reached the agent.
        add(AgentEventKind::Text("Third".into()));
        add(AgentEventKind::HintDropped { id: "h1".into() });
        assert_eq!(db.last_agent_text("a").unwrap().as_deref(), Some("Third"));
        add(AgentEventKind::HintDelivered { id: "h2".into() });
        assert_eq!(db.last_agent_text("a").unwrap(), None);
        add(AgentEventKind::Text("Fourth".into()));
        assert_eq!(db.last_agent_text("a").unwrap().as_deref(), Some("Fourth"));
    }

    #[test]
    fn agents_round_trip() {
        let db = Db::in_memory();
        let agent = |id, status| AgentSession {
            pr: None,
            ..agent(id, status)
        };
        db.create_agent(&agent("a", AgentStatus::Running)).unwrap();
        db.create_agent(&agent("b", AgentStatus::AwaitingApproval))
            .unwrap();
        db.create_agent(&agent("c", AgentStatus::Failed)).unwrap();
        db.create_agent(&agent("d", AgentStatus::Creating)).unwrap();
        db.create_agent(&agent("e", AgentStatus::Background))
            .unwrap();
        assert_eq!(
            db.agent("e").unwrap(),
            Some(agent("e", AgentStatus::Background))
        );
        assert_eq!(
            db.agent("a").unwrap(),
            Some(agent("a", AgentStatus::Running))
        );
        assert_eq!(
            db.agent("d").unwrap(),
            Some(agent("d", AgentStatus::Creating))
        );
        assert_eq!(db.agent("x").unwrap(), None);

        assert_eq!(db.backend_session("a").unwrap(), None);
        db.set_backend_session("a", "session-a").unwrap();
        assert_eq!(
            db.backend_session("a").unwrap().as_deref(),
            Some("session-a")
        );
        db.add_agent_cost("a", 0.25).unwrap();
        db.add_agent_cost("a", 0.5).unwrap();
        assert_eq!(db.agent("a").unwrap().unwrap().cost, 0.75);
        db.set_agent_usage("a", None, Some(200_000)).unwrap();
        db.set_agent_usage("a", Some(1_000), None).unwrap();
        let a = db.agent("a").unwrap().unwrap();
        assert_eq!(
            (a.context_tokens, a.context_window),
            (Some(1_000), Some(200_000))
        );
        db.set_agent_summary("a", "Fix the flaky test").unwrap();
        assert_eq!(
            db.agent("a").unwrap().unwrap().summary.as_deref(),
            Some("Fix the flaky test")
        );
        db.set_agent_model("a", "claude-opus-4-6").unwrap();
        assert_eq!(
            db.agent("a").unwrap().unwrap().model.as_deref(),
            Some("claude-opus-4-6")
        );
        let landed = Landed::PullRequest {
            number: 3,
            url: "https://github.com/o/n/pull/3".into(),
            branch: "feat".into(),
        };
        db.set_agent_landed("a", &landed).unwrap();
        db.set_agent_base("a", "t").unwrap();
        let a = db.agent("a").unwrap().unwrap();
        assert_eq!((a.landed, a.base_sha.as_str()), (Some(landed), "t"));
        let pr = |number| grenadine_core::api::LandedPr {
            number,
            url: format!("https://github.com/o/n/pull/{number}"),
            branch: format!("feat-{number}"),
        };
        let landed = Landed::Stack {
            prs: vec![pr(3), pr(4)],
        };
        db.set_agent_landed("a", &landed).unwrap();
        assert_eq!(db.agent("a").unwrap().unwrap().landed, Some(landed));

        db.interrupt_agents().unwrap();
        // Newest first: e, d, c, b, a.
        let statuses: Vec<_> = db.agents().unwrap().iter().map(|a| a.status).collect();
        assert_eq!(
            statuses,
            [
                AgentStatus::Interrupted,
                AgentStatus::Interrupted,
                AgentStatus::Failed,
                AgentStatus::Interrupted,
                AgentStatus::Interrupted,
            ]
        );

        let text = AgentEventKind::Text("hi".into());
        assert_eq!(db.append_agent_event("a", &text, 1_000).unwrap(), 1);
        assert_eq!(db.append_agent_event("b", &text, 1_000).unwrap(), 1);
        assert_eq!(
            db.append_agent_event("a", &AgentEventKind::Error("e".into()), 2_000)
                .unwrap(),
            2
        );
        // An event stored before times were recorded has no `at`.
        db.conn()
            .execute(
                "INSERT INTO agent_events (agent_id, seq, event) VALUES ('a', 3, '{\"text\":\"old\"}')",
                [],
            )
            .unwrap();
        assert_eq!(
            db.agent_events("a").unwrap(),
            [
                AgentEvent {
                    seq: Some(1),
                    at: Some(1_000),
                    kind: text.clone()
                },
                AgentEvent {
                    seq: Some(2),
                    at: Some(2_000),
                    kind: AgentEventKind::Error("e".into())
                },
                AgentEvent {
                    seq: Some(3),
                    at: None,
                    kind: AgentEventKind::Text("old".into())
                },
            ]
        );
        // Events need their session.
        assert!(db.append_agent_event("x", &text, 3_000).is_err());

        db.add_agent_image("a", "i", "image/png", b"png").unwrap();
        assert_eq!(
            db.agent_image("i").unwrap(),
            Some(("image/png".into(), b"png".to_vec()))
        );
        assert_eq!(db.agent_image("j").unwrap(), None);

        assert!(db.delete_agent("a").unwrap());
        assert!(!db.delete_agent("a").unwrap());
        assert_eq!(db.agent_events("a").unwrap(), []);
        assert_eq!(db.agent_image("i").unwrap(), None);
    }

    #[test]
    fn sessions_created_in_the_same_second_keep_their_creation_order() {
        // created_at is in whole seconds, so sessions started in quick
        // succession tie; their ids are random and mustn't decide.
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        for id in ["b", "a", "c"] {
            db.create_agent(&AgentSession {
                pr: Some(7),
                created_at: 1,
                ..agent(id, AgentStatus::Idle)
            })
            .unwrap();
        }
        let ids: Vec<_> = db
            .pr_agents(&key)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, ["b", "a", "c"]);
        let ids: Vec<_> = db
            .agents_unchecked()
            .unwrap()
            .into_iter()
            .map(|(s, _)| s.id)
            .collect();
        assert_eq!(ids, ["c", "a", "b"]);
    }

    /// A PR's agents are the interactive sessions in its repository that
    /// started from it or opened it, oldest first.
    #[test]
    fn pr_agents_are_the_sessions_that_started_from_or_opened_it() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        let at = |id: &str, pr: Option<u64>, created_at: i64| AgentSession {
            pr,
            created_at,
            ..agent(id, AgentStatus::Idle)
        };
        // Sessions that started from o/n#7, opened it, and did both; the
        // last is listed once, all oldest first.
        db.create_agent(&at("started", Some(7), 2)).unwrap();
        db.create_agent(&at("opened", None, 1)).unwrap();
        db.create_agent(&at("both", Some(7), 3)).unwrap();
        db.add_agent_pr("opened", &key, "OPEN").unwrap();
        db.add_agent_pr("both", &key, "OPEN").unwrap();
        // One in another repository, one that opened a different PR, and
        // one that opened the same number in another repository.
        db.create_agent(&AgentSession {
            pr: Some(7),
            ..AgentSession::fixture("other-repo", "o/m")
        })
        .unwrap();
        db.create_agent(&at("other-pr", None, 4)).unwrap();
        db.add_agent_pr(
            "other-pr",
            &PrKey {
                repo: "o/n".into(),
                number: 8,
            },
            "OPEN",
        )
        .unwrap();
        db.create_agent(&at("other-repo-pr", None, 5)).unwrap();
        db.add_agent_pr(
            "other-repo-pr",
            &PrKey {
                repo: "o/m".into(),
                number: 7,
            },
            "OPEN",
        )
        .unwrap();
        // An auto-review that covers the PR doesn't count.
        db.create_agent(&AgentSession {
            pr: Some(7),
            kind: SessionKind::AutoReview,
            ..agent("auto-review", AgentStatus::Idle)
        })
        .unwrap();
        // Neither does one whose backend this build doesn't know.
        db.create_agent(&at("unknown", Some(7), 6)).unwrap();
        db.set_agent_backend_raw("unknown", "hal", "usd");

        let ids: Vec<_> = db
            .pr_agents(&key)
            .unwrap()
            .into_iter()
            .map(|s| s.id)
            .collect();
        assert_eq!(ids, ["opened", "started", "both"]);
        assert_eq!(
            db.pr_agents(&PrKey {
                number: 8,
                ..key.clone()
            })
            .unwrap()
            .len(),
            1
        );
    }

    /// A session's associated PRs start with the PR it started from,
    /// open and untitled until a poll looks it up.
    #[test]
    fn create_agent_records_the_start_pr() {
        let db = Db::in_memory();
        db.create_agent(&agent("a", AgentStatus::Idle)).unwrap();
        db.create_agent(&AgentSession {
            pr: None,
            ..agent("b", AgentStatus::Idle)
        })
        .unwrap();

        let list = db.agent_pr_list("a").unwrap();
        assert_eq!(
            list.iter()
                .map(|p| (p.key.repo.as_str(), p.key.number))
                .collect::<Vec<_>>(),
            [("o/n", 7)]
        );
        assert_eq!(list[0].state, "OPEN");
        assert_eq!(list[0].title, None);
        assert_eq!(
            db.agent("a").unwrap().unwrap().prs,
            Some(AgentPrs {
                merged: 0,
                total: 1,
                conflicting: 0,
                failing: 0
            })
        );
        // A session that started on the trunk has none.
        assert!(db.agent_pr_list("b").unwrap().is_empty());
        assert_eq!(db.agent("b").unwrap().unwrap().prs, None);
    }

    /// A session remembers the session that handed it off.
    #[test]
    fn agents_keep_who_handed_them_off() {
        let db = Db::in_memory();
        db.create_agent(&agent("a", AgentStatus::Idle)).unwrap();
        db.create_agent(&AgentSession {
            handed_off_from: Some("a".into()),
            ..agent("b", AgentStatus::Idle)
        })
        .unwrap();
        assert_eq!(db.agent("a").unwrap().unwrap().handed_off_from, None);
        assert_eq!(
            db.agent("b").unwrap().unwrap().handed_off_from.as_deref(),
            Some("a")
        );
    }

    /// A closed PR is looked up again, in case it's reopened, until the
    /// session is done with it.
    #[test]
    fn refreshes_closed_prs_still_associated() {
        let db = Db::in_memory();
        db.create_agent(&AgentSession {
            pr: None,
            ..agent("a", AgentStatus::Idle)
        })
        .unwrap();
        let pr = AssociatedPr {
            number: 1,
            url: "u".into(),
            branch: "b".into(),
            opened: true,
            pushed: true,
            seen: None,
        };
        db.associate_prs("a", "o/n", 0, &[pr]).unwrap();
        let key = PrKey {
            repo: "o/n".into(),
            number: 1,
        };
        let poll = |state: &str| {
            let status = crate::github::PrStatus {
                state: state.into(),
                queued: false,
                conflicting: None,
                title: "t".into(),
                base_ref: "main".into(),
                head_oid: "h".into(),
                ci: None,
            };
            db.set_agent_pr_state(&key, &status).unwrap();
            db.agent_prs_to_refresh().unwrap().len()
        };
        assert_eq!(poll("CLOSED"), 1);
        assert_eq!(poll("OPEN"), 1);
        assert_eq!(poll("MERGED"), 0);
        poll("CLOSED");
        db.retire_prs("a", "o/n", &[1]).unwrap();
        assert_eq!(db.agent_prs_to_refresh().unwrap(), []);
    }

    #[test]
    fn agent_prs() {
        let db = Db::in_memory();
        let no_pr = |id| AgentSession {
            pr: None,
            ..agent(id, AgentStatus::Idle)
        };
        db.create_agent(&no_pr("a")).unwrap();
        db.create_agent(&no_pr("b")).unwrap();
        let prs = |id| db.agent(id).unwrap().unwrap().prs;
        assert_eq!(prs("a"), None);

        let key = |number| PrKey {
            repo: "o/n".into(),
            number,
        };
        for number in [1, 2, 3] {
            db.add_agent_pr("a", &key(number), "OPEN").unwrap();
        }
        // Again, as a stale state, which changes nothing.
        db.add_agent_pr("a", &key(1), "MERGED").unwrap();
        db.add_agent_pr("b", &key(2), "OPEN").unwrap();
        let counts = |merged, total, conflicting, failing| {
            Some(AgentPrs {
                merged,
                total,
                conflicting,
                failing,
            })
        };
        assert_eq!(prs("a"), counts(0, 3, 0, 0));
        // Untitled PRs are looked up too, so ones recorded before titles
        // existed get one.
        assert_eq!(db.agent_prs_to_refresh().unwrap(), [key(1), key(2), key(3)]);

        let status = |state: &str, conflicting: Option<bool>| crate::github::PrStatus {
            state: state.into(),
            queued: false,
            conflicting,
            title: "t".into(),
            base_ref: "main".into(),
            head_oid: "h".into(),
            ci: None,
        };

        // PR 2 conflicts, and it still does while GitHub can't tell.
        let conflicting = status("OPEN", Some(true));
        assert!(db.set_agent_pr_state(&key(2), &conflicting).unwrap());
        // The same status changes nothing.
        assert!(!db.set_agent_pr_state(&key(2), &conflicting).unwrap());
        let mut still_conflicting = conflicting.clone();
        still_conflicting.conflicting = None;
        assert!(!db.set_agent_pr_state(&key(2), &still_conflicting).unwrap());
        assert_eq!(prs("a"), counts(0, 3, 1, 0));
        assert_eq!(prs("b"), counts(0, 1, 1, 0));
        // A change in the checks alone is a change.
        let mut failing = still_conflicting.clone();
        failing.ci = Some(CiStatus::Failing);
        assert!(db.set_agent_pr_state(&key(2), &failing).unwrap());
        // A conflicting PR counts as conflicting, not failing, and a
        // queued PR counts as neither.
        assert_eq!(prs("a"), counts(0, 3, 1, 0));
        let mut queued = failing.clone();
        queued.queued = true;
        assert!(db.set_agent_pr_state(&key(2), &queued).unwrap());
        assert_eq!(prs("a"), counts(0, 3, 0, 0));
        assert!(db.set_agent_pr_state(&key(2), &failing).unwrap());

        let list = db.agent_pr_list("a").unwrap();
        assert_eq!(
            list.iter().map(|p| p.key.number).collect::<Vec<_>>(),
            [1, 2, 3]
        );
        assert_eq!(list[1].state, "OPEN");
        assert_eq!(list[1].title.as_deref(), Some("t"));
        assert_eq!(list[1].ci, Some(CiStatus::Failing));
        assert!(list[1].conflicting);
        assert_eq!(list[0].title, None);

        assert!(
            db.set_agent_pr_state(&key(2), &status("OPEN", Some(false)))
                .unwrap()
        );
        assert_eq!(prs("a"), counts(0, 3, 0, 0));
        // Failing checks count on an open PR that neither conflicts nor
        // is queued.
        let mut failing_only = status("OPEN", Some(false));
        failing_only.ci = Some(CiStatus::Failing);
        assert!(db.set_agent_pr_state(&key(2), &failing_only).unwrap());
        assert_eq!(prs("a"), counts(0, 3, 0, 1));
        assert!(
            db.set_agent_pr_state(&key(2), &status("OPEN", Some(true)))
                .unwrap()
        );

        assert!(
            db.set_agent_pr_state(&key(1), &status("MERGED", None))
                .unwrap()
        );
        assert!(
            !db.set_agent_pr_state(&key(1), &status("MERGED", None))
                .unwrap()
        );
        // Only open PRs count as conflicting.
        assert!(
            db.set_agent_pr_state(&key(2), &status("MERGED", None))
                .unwrap()
        );
        // A PR closed without merging counts in neither number.
        assert!(
            db.set_agent_pr_state(&key(3), &status("CLOSED", None))
                .unwrap()
        );
        assert_eq!(prs("a"), counts(2, 2, 0, 0));
        assert_eq!(prs("b"), counts(1, 1, 0, 0));
        // All titled, and none open: nothing left to look up.
        assert_eq!(db.agent_prs_to_refresh().unwrap(), []);

        db.delete_agent("a").unwrap();
        let rows: i64 = db
            .conn()
            .query_row("SELECT COUNT(*) FROM agent_prs", [], |r| r.get(0))
            .unwrap();
        assert_eq!(rows, 1);
    }

    #[test]
    fn agent_pr_queue_state_round_trip() {
        let db = Db::in_memory();
        db.create_agent(&agent("a", AgentStatus::Idle)).unwrap();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        db.add_agent_pr("a", &key, "OPEN").unwrap();
        let status = |queued| crate::github::PrStatus {
            state: "OPEN".into(),
            queued,
            conflicting: Some(false),
            title: "t".into(),
            base_ref: "main".into(),
            head_oid: "h".into(),
            ci: None,
        };
        // A poll that reports the same values changes nothing.
        assert!(db.set_agent_pr_state(&key, &status(false)).unwrap());
        assert!(!db.set_agent_pr_state(&key, &status(false)).unwrap());
        assert!(!db.agent_pr_list("a").unwrap()[0].queued);
        // Joining the queue alone is a change.
        assert!(db.set_agent_pr_state(&key, &status(true)).unwrap());
        assert!(!db.set_agent_pr_state(&key, &status(true)).unwrap());
        assert!(db.agent_pr_list("a").unwrap()[0].queued);
    }

    #[test]
    fn queued_round_trips() {
        let db = Db::in_memory();
        let key = PrKey {
            repo: "o/n".into(),
            number: 7,
        };
        db.set_inbox_results(1, Ok(std::slice::from_ref(&hit(&key))), None)
            .unwrap();
        // Before a sync, the PR isn't known to be queued.
        assert!(!db.inbox_prs(1).unwrap()[0].queued);
        assert_eq!(db.sync_mark(&key).unwrap(), None);

        let mut meta = meta(&key);
        meta.queued = true;
        db.store_sync(&meta, &[], &[], None, false, None).unwrap();
        assert!(db.pr(&key).unwrap().unwrap().summary.queued);
        assert!(db.inbox_prs(1).unwrap()[0].queued);
        assert_eq!(db.sync_mark(&key).unwrap().unwrap().queued, Some(true));
    }

    #[test]
    fn backfills_skill_uses() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let backfill = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::BackfillSkillUses))
            .unwrap();
        migrate(&mut conn, backfill).unwrap();
        for (id, repo, kind) in [
            ("a", "o/n", "interactive"),
            ("b", "o/n", "interactive"),
            ("c", "o/other", "interactive"),
            ("review", "o/n", "auto_review"),
        ] {
            conn.execute(
                "INSERT INTO agents (id, repo, title, branch, worktree, base_sha, status, created_at, kind)
                 VALUES (?, ?, 't', 'b', '/w', 's', 'idle', 0, ?)",
                [id, repo, kind],
            )
            .unwrap();
        }
        let prompts = [
            ("review", "/foo Review pull request", Some(30_000)),
            ("a", "/foo do it", Some(10_000)),
            ("a", "/foo again", None),
            ("b", "/foo", Some(5_000)),
            ("b", "/bar x", Some(7_000)),
            ("b", "/tmp/x is full", Some(8_000)),
            ("b", "no command", Some(9_000)),
            ("c", "/foo", Some(20_000)),
        ];
        for (id, prompt, at) in prompts {
            conn.execute(
                "INSERT INTO agent_events (agent_id, seq, event, at)
                 SELECT ?1, COALESCE(MAX(seq) + 1, 1), ?2, ?3 FROM agent_events WHERE agent_id = ?1",
                params![
                    id,
                    serde_json::to_string(&AgentEventKind::Prompt(prompt.into())).unwrap(),
                    at
                ],
            )
            .unwrap();
        }
        migrate(&mut conn, MIGRATIONS.len()).unwrap();
        let uses: Vec<(String, String, u64, Option<i64>)> = conn
            .prepare("SELECT repo, name, count, last_used FROM skill_uses ORDER BY repo, name")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            uses,
            [
                ("o/n".into(), "bar".into(), 1, Some(7)),
                ("o/n".into(), "foo".into(), 3, Some(10)),
                ("o/other".into(), "foo".into(), 1, Some(20)),
            ]
        );
    }

    /// Sessions from before the column get it from their transcript.
    #[test]
    fn backfills_terminal_only() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let column = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::Sql(s) if s.contains("ADD COLUMN terminal_only")))
            .unwrap();
        migrate(&mut conn, column).unwrap();
        for (id, event) in [
            ("a", AgentEventKind::TerminalOnly),
            ("b", AgentEventKind::Prompt("terminal_only".into())),
        ] {
            conn.execute(
                "INSERT INTO agents (id, repo, title, branch, worktree, base_sha, status, created_at)
                 VALUES (?, 'o/n', 't', 'b', '/w', 's', 'idle', 0)",
                [id],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO agent_events (agent_id, seq, event) VALUES (?, 1, ?)",
                [id, &serde_json::to_string(&event).unwrap()],
            )
            .unwrap();
        }
        migrate(&mut conn, MIGRATIONS.len()).unwrap();
        let started: Vec<(String, bool)> = conn
            .prepare("SELECT id, terminal_only FROM agents ORDER BY id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(started, [("a".into(), true), ("b".into(), false)]);
    }

    #[test]
    fn keeps_slash_commands_and_their_uses() {
        let db = Db::in_memory();
        for id in ["a", "b"] {
            db.create_agent(&AgentSession::fixture(id, "o/n")).unwrap();
        }
        let names = |n: &[&str]| n.iter().map(|n| n.to_string()).collect::<Vec<_>>();
        assert_eq!(db.agent_slash_commands("a").unwrap(), None);
        assert_eq!(
            db.repo_slash_commands("o/n", AgentBackend::Claude).unwrap(),
            None
        );

        db.set_slash_commands("a", "o/n", AgentBackend::Claude, &names(&["bar", "foo"]), 1)
            .unwrap();
        db.set_slash_commands("b", "o/n", AgentBackend::Claude, &names(&["foo"]), 2)
            .unwrap();
        assert_eq!(
            db.agent_slash_commands("a").unwrap(),
            Some(names(&["bar", "foo"]))
        );
        // An automatic review only keeps its own.
        db.create_agent(&AgentSession {
            kind: SessionKind::AutoReview,
            ..AgentSession::fixture("review", "o/n")
        })
        .unwrap();
        db.set_slash_commands("review", "o/n", AgentBackend::Claude, &names(&["old"]), 3)
            .unwrap();
        assert_eq!(
            db.agent_slash_commands("review").unwrap(),
            Some(names(&["old"]))
        );
        // The repository keeps the latest interactive session's.
        assert_eq!(
            db.repo_slash_commands("o/n", AgentBackend::Claude).unwrap(),
            Some(names(&["foo"]))
        );
        assert_eq!(
            db.repo_slash_commands("o/n", AgentBackend::Devin).unwrap(),
            None
        );

        db.add_skill_use("o/n", "foo", 3).unwrap();
        db.add_skill_use("o/n", "foo", 4).unwrap();
        db.add_skill_use("o/other", "bar", 4).unwrap();
        assert_eq!(
            db.with_uses("o/n", names(&["bar", "foo"])).unwrap(),
            [
                SlashCommand {
                    name: "bar".into(),
                    uses: 0
                },
                SlashCommand {
                    name: "foo".into(),
                    uses: 2
                },
            ]
        );
    }

    #[test]
    fn backfills_agent_prs() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let backfill = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::BackfillAgentPrs))
            .unwrap();
        migrate(&mut conn, backfill).unwrap();
        conn.execute(
            "INSERT INTO agents (id, repo, title, branch, worktree, base_sha, status, created_at)
             VALUES ('a', 'o/n', 't', 'b', '/w', 's', 'idle', 0)",
            [],
        )
        .unwrap();
        let db = Db {
            conn: Mutex::new(conn),
            _lock: None,
        };
        let events = [
            AgentEventKind::ToolUse {
                id: "t".into(),
                name: "Bash".into(),
                input: r#"{"command":"gh pr create --fill"}"#.into(),
                parent: None,
            },
            AgentEventKind::ToolResult {
                id: "t".into(),
                content: "https://github.com/o/n/pull/4".into(),
                is_error: false,
                patch: Vec::new(),
                images: Vec::new(),
            },
        ];
        // The schema at the backfill's position has no `at` column yet.
        for e in &events {
            db.conn()
                .execute(
                    "INSERT INTO agent_events (agent_id, seq, event)
                     SELECT 'a', COALESCE(MAX(seq) + 1, 1), ? FROM agent_events WHERE agent_id = 'a'",
                    [serde_json::to_string(e).unwrap()],
                )
                .unwrap();
        }
        migrate(&mut db.conn(), MIGRATIONS.len()).unwrap();
        assert_eq!(
            db.agent_prs_to_refresh().unwrap(),
            [PrKey {
                repo: "o/n".into(),
                number: 4
            }]
        );
    }

    /// Sessions that started from a PR get it among their associated
    /// PRs, unless a poll recorded it already.
    #[test]
    fn backfills_start_prs() {
        let mut conn = Connection::open_in_memory().unwrap();
        conn.pragma_update(None, "foreign_keys", true).unwrap();
        let backfill = MIGRATIONS
            .iter()
            .position(|m| matches!(m, Migration::Sql(sql) if sql.contains("pr_number IS NOT NULL")))
            .unwrap();
        migrate(&mut conn, backfill).unwrap();
        // One session started from a PR, one from the trunk, and one
        // whose start PR is recorded already.
        conn.execute(
            "INSERT INTO agents
                (id, repo, pr_number, title, branch, worktree, base_sha, status, created_at)
             VALUES ('started', 'o/n', 7, 't', 'b', '/w', 's', 'idle', 0),
                    ('trunk', 'o/n', NULL, 't', 'b', '/w', 's', 'idle', 0),
                    ('known', 'o/n', 8, 't', 'b', '/w', 's', 'idle', 0)",
            [],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_prs (agent_id, repo, number, state, title)
             VALUES ('known', 'o/n', 8, 'MERGED', 'done')",
            [],
        )
        .unwrap();

        migrate(&mut conn, MIGRATIONS.len()).unwrap();
        let rows: Vec<(String, u64, String, Option<String>)> = conn
            .prepare("SELECT agent_id, number, state, title FROM agent_prs ORDER BY agent_id")
            .unwrap()
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert_eq!(
            rows,
            [
                ("known".into(), 8, "MERGED".into(), Some("done".into())),
                ("started".into(), 7, "OPEN".into(), None),
            ]
        );
    }

    #[test]
    fn cleanup_items_round_trip() {
        let db = Db::in_memory();
        let session = agent("a", AgentStatus::Idle);
        db.add_cleanup_items(&session, &[("old".into(), "d1".into())], 1)
            .unwrap();
        db.add_cleanup_items(
            &session,
            &[("new".into(), "d2".into()), ("newer".into(), "d3".into())],
            2,
        )
        .unwrap();
        let items = db.cleanup_items().unwrap();
        let titles: Vec<_> = items.iter().map(|i| i.title.as_str()).collect();
        assert_eq!(titles, ["new", "newer", "old"]);
        assert_eq!(
            items[2],
            CleanupItem {
                id: items[2].id,
                repo: "o/n".into(),
                session_id: "a".into(),
                session_title: "t".into(),
                title: "old".into(),
                detail: "d1".into(),
                created_at: 1,
                handed_off_to: None,
                backend: AgentBackend::Claude,
            }
        );

        db.set_cleanup_handed_off(&[items[0].id, items[2].id], "s")
            .unwrap();
        let handed: Vec<_> = db
            .cleanup_items()
            .unwrap()
            .into_iter()
            .map(|i| i.handed_off_to)
            .collect();
        assert_eq!(handed, [Some("s".into()), None, Some("s".into())]);

        assert!(db.delete_cleanup_item(items[1].id).unwrap());
        assert!(!db.delete_cleanup_item(items[1].id).unwrap());
        assert_eq!(db.cleanup_items().unwrap().len(), 2);
    }
}
