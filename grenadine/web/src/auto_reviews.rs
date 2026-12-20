//! The Auto-reviews tab: the reviews of the viewer's own PRs that the
//! server started, each in an unattended session of its own. Also the
//! section of a PR's sidebar that shows its latest review and asks for
//! another.

use grenadine_core::api::{
    AutoReview, AutoReviewDetail, AutoReviewEntry, AutoReviewState, PrKey, RepoSettings,
};
use leptos::prelude::*;

use crate::agents::{cost, status_class, status_label};
use crate::{GithubLink, Route, Updates, ago, api, github_url, hash_for};

/// The tab's page.
pub const LIST: &str = "#/auto-reviews";

/// The page of the review that session `id` is doing.
pub fn hash(id: &str) -> String {
    format!("{LIST}/{id}")
}

/// The page of the review `id`, which shows its session while it has one
/// and what the session said once it's deleted.
pub fn page_hash(id: i64) -> String {
    format!("{LIST}/review/{id}")
}

fn state_label(s: AutoReviewState) -> &'static str {
    match s {
        AutoReviewState::Queued => "queued",
        AutoReviewState::Running => "reviewing…",
        AutoReviewState::Posted => "posted",
        AutoReviewState::Unposted => "didn't post",
        AutoReviewState::Failed => "failed",
        AutoReviewState::Cancelled => "cancelled",
        AutoReviewState::Skipped => "skipped",
    }
}

fn state_class(s: AutoReviewState) -> &'static str {
    match s {
        AutoReviewState::Queued => "agent-status waiting",
        AutoReviewState::Running => "agent-status running",
        AutoReviewState::Posted => "agent-status posted",
        AutoReviewState::Unposted => "agent-status attention",
        AutoReviewState::Failed => "agent-status failed",
        AutoReviewState::Cancelled | AutoReviewState::Skipped => "agent-status",
    }
}

/// The reviews, newest first, down the left of the tab.
#[component]
pub fn Sidebar(route: Signal<Route>) -> impl IntoView {
    let updates = expect_context::<Updates>();
    let reviews = LocalResource::new(move || {
        updates.agents.track();
        updates.auto_reviews.track();
        api::auto_reviews()
    });
    view! {
        <aside class="agent-sidebar">
            <h2 class="agent-repo-name"><span>"Reviews of your PRs"</span></h2>
            {move || match reviews.get() {
                None => view! { <p class="muted pad">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <p class="error pad">{e}</p> }.into_any(),
                Some(Ok(list)) if list.is_empty() => view! {
                    <p class="agent-none muted">"No reviews yet."</p>
                }.into_any(),
                Some(Ok(list)) => view! {
                    <ul class="agent-list">
                        {list.into_iter().map(|r| view! { <Entry review=r route=route /> }).collect_view()}
                    </ul>
                }.into_any(),
            }}
        </aside>
    }
}

#[component]
fn Entry(review: AutoReviewEntry, route: Signal<Route>) -> impl IntoView {
    let session = review.session.clone();
    let id = review.id;
    let selected = move || {
        route.with(|r| match r {
            Route::AutoReviewPage(page) => *page == id,
            Route::AutoReview(s) => Some(s) == session.as_ref(),
            _ => false,
        })
    };
    let href = page_hash(id);
    let badge = badge(&review);
    let mut meta = vec![
        review.head_oid.chars().take(8).collect::<String>(),
        cost(review.cost, review.cost_unit),
    ];
    if review.manual {
        meta.push("asked for".into());
    }
    if let Some(same_as) = &review.same_as {
        meta.push(format!(
            "same changes as {}",
            same_as.chars().take(8).collect::<String>()
        ));
    }
    let meta = meta.join(" · ");
    view! {
        <li class="agent-entry">
            // Links can't nest, so the row's link is an overlay over the
            // li; the body sits next to it so the GitHub icon can be
            // clicked.
            <a class="agent-item overlay" class:selected=selected href=href title=review.error.clone()></a>
            <div class="agent-item-body">
                <span class="agent-title" title=review.title.clone()>{review.title.clone()}</span>
                <span class="agent-status-line">
                    {badge}
                    <span class="agent-meta muted">
                        {format!("{}#{}", review.key.repo, review.key.number)}
                        <GithubLink url=github_url(&review.key) />
                        {format!(" · {meta}")}
                    </span>
                </span>
            </div>
        </li>
    }
}

/// The tab's page when no review is picked.
#[component]
pub fn Overview() -> impl IntoView {
    let updates = expect_context::<Updates>();
    let wait = move || {
        let now = (js_sys::Date::now() / 1000.0) as i64;
        let until = updates.sync.with(|s| s.reviews_paused_until);
        until.filter(|&t| t > now).map(|t| {
            let text = format!(
                "New reviews wait for GitHub's rate limit until {}. Reviews you ask for still start.",
                crate::topbar::hm(t)
            );
            view! { <p class="auto-review-wait">{text}</p> }
        })
    };
    view! {
        <div class="auto-reviews-overview">
            <h1>"Auto-reviews"</h1>
            {wait}
            <p>
                "Grenadine reviews the pull requests you open in its repositories, each in an "
                "unattended agent session that posts its review on the pull request. A session "
                "whose review is on GitHub is deleted, but its transcript stays on the review's "
                "page; one that failed or didn't post is kept so you can see why."
            </p>
            <p class="muted">
                "Which pull requests get reviewed, and the skill a review runs, are in each "
                "repository's settings: the gear next to its name in the Agents tab."
            </p>
            <p class="muted">
                "To review one of your pull requests now, use Review now in the Auto-review "
                "section of its page's sidebar. A pull request has at most one review queued "
                "or running at a time."
            </p>
        </div>
    }
}

/// What a review's page shows, so that refetches only remount it when
/// that changes.
#[derive(Clone, PartialEq)]
enum Shown {
    Loading,
    Failed(String),
    Missing,
    /// The session doing the review, by its id.
    Live(String),
    /// The review without a session, and what its deleted one said if
    /// that was kept.
    Ended(Box<AutoReviewDetail>),
}

/// The page of one review: its session while there is one, then what
/// the session said.
#[component]
pub fn ReviewPage(id: i64) -> impl IntoView {
    let updates = expect_context::<Updates>();
    // Whether the review's session is gone and the review has ended or its
    // transcript was kept, which is written once, so that there is
    // nothing left to refetch. Until then, any session's change can be
    // this review's.
    let settled = StoredValue::new(false);
    // The resource can't stop tracking itself, since an AsyncDerived
    // keeps the sources of its earlier runs; a memo drops them, so this
    // one leaves the updates behind once the review is settled.
    let changed = Memo::new(move |prev: Option<&(u64, u64)>| match prev {
        Some(&prev) if settled.get_value() => prev,
        _ => (updates.agents.get(), updates.auto_reviews.get()),
    });
    let detail = LocalResource::new(move || {
        changed.track();
        api::auto_review(id)
    });
    let shown = Memo::new(move |prev: Option<&Shown>| match detail.get() {
        None => prev.cloned().unwrap_or(Shown::Loading),
        Some(Err(e)) => Shown::Failed(e),
        Some(Ok(None)) => Shown::Missing,
        Some(Ok(Some(d))) => match d.review.session.clone() {
            Some(session) => Shown::Live(session),
            None => {
                if d.saved.is_some() || d.review.finished_at.is_some() {
                    settled.set_value(true);
                }
                Shown::Ended(Box::new(d))
            }
        },
    });
    move || match shown.get() {
        Shown::Loading => {
            view! { <main class="main"><p class="muted pad">"Loading…"</p></main> }.into_any()
        }
        Shown::Failed(e) => {
            view! { <main class="main"><p class="error pad">{e}</p></main> }.into_any()
        }
        Shown::Missing => view! {
            <main class="main"><p class="muted pad">"There is no such review."</p></main>
        }
        .into_any(),
        Shown::Live(session) => {
            view! { <crate::agents::AgentView id=session read_only=true /> }.into_any()
        }
        Shown::Ended(d) => {
            // Only a queued due review's note depends on the pause.
            let paused_until = (d.review.state == AutoReviewState::Queued && !d.review.manual)
                .then(|| updates.sync.with(|s| s.reviews_paused_until))
                .flatten();
            ended(*d, paused_until)
        }
    }
}

/// The page of a review whose session is gone or hasn't started.
/// `paused_until` is when the pause for GitHub's rate limit ends, if
/// one is on.
fn ended(d: AutoReviewDetail, paused_until: Option<i64>) -> AnyView {
    let AutoReviewDetail {
        review,
        saved,
        events,
    } = d;
    let now = (js_sys::Date::now() / 1000.0) as i64;
    let mut meta = vec![
        review.head_oid.chars().take(8).collect::<String>(),
        cost(review.cost, review.cost_unit),
    ];
    if let Some(same_as) = &review.same_as {
        meta.push(format!(
            "same changes as {}",
            same_as.chars().take(8).collect::<String>()
        ));
    }
    meta.push(match review.finished_at {
        Some(t) => ago(now, t),
        None if review.state == AutoReviewState::Queued => {
            format!("{} {}", queued_verb(&review), ago(now, review.started_at))
        }
        None => format!("started {}", ago(now, review.started_at)),
    });
    // The session's title says it's a review, as it did while it ran.
    let title = match &saved {
        Some(s) => s.title.clone(),
        None => format!("Review #{}: {}", review.key.number, review.title),
    };
    let note = match (&saved, review.state) {
        (Some(_), _) => None,
        (None, AutoReviewState::Queued) => Some(
            paused_note(&review, paused_until, now)
                .unwrap_or_else(|| "Waits to start until one of the running reviews ends.".into()),
        ),
        (None, AutoReviewState::Running) => Some("Starting its session…".into()),
        (None, AutoReviewState::Skipped) => Some(
            "No session ran: the PR changes what it did at an earlier reviewed commit, e.g. after a rebase."
                .into(),
        ),
        (None, _) => {
            Some("This review's session was deleted, and its transcript wasn't kept.".into())
        }
    };
    view! {
        <div class="agent-page">
            <div class="agent-panes">
                <main class="main">
                    <div class="agent">
                        <header class="agent-header">
                            <h1>{title}</h1>
                            <p class="muted">
                                {badge(&review)}
                                " "
                                <a href=hash_for(&review.key)>{format!("{}#{}", review.key.repo, review.key.number)}</a>
                                <GithubLink url=github_url(&review.key) />
                                {format!(" · {}", meta.join(" · "))}
                            </p>
                            {review.error.clone().map(|e| view! { <p class="muted auto-review-error">{e}</p> })}
                            {note.map(|n| view! { <p class="muted auto-review-note">{n}</p> })}
                        </header>
                        {saved.map(|s| view! { <crate::agents::SavedTranscript session=s events=events /> })}
                    </div>
                </main>
            </div>
        </div>
    }
    .into_any()
}

/// How a queued `review` came to be queued: asked for, or found due
/// while every slot was taken.
fn queued_verb(review: &AutoReviewEntry) -> &'static str {
    if review.manual { "asked" } else { "queued" }
}

/// What the queued `review` waits for, if not for a free slot: a due
/// one waits out a pause for GitHub's rate limit that lasts until
/// `paused_until`, and an asked-for one doesn't.
fn paused_note(review: &AutoReviewEntry, paused_until: Option<i64>, now: i64) -> Option<String> {
    let until = paused_until.filter(|&t| t > now && !review.manual)?;
    Some(format!(
        "Waits for GitHub's rate limit until {}, then for a free slot.",
        crate::topbar::hm(until)
    ))
}

/// The badge of `review`: its session's status while it runs.
fn badge(review: &AutoReviewEntry) -> AnyView {
    match (review.state, review.status) {
        (AutoReviewState::Running, Some(status)) => {
            view! { <span class=status_class(status)>{status_label(status)}</span> }.into_any()
        }
        (state, _) => {
            view! { <span class=state_class(state)>{state_label(state)}</span> }.into_any()
        }
    }
}

/// The PR as the PR box's rate limit note needs it.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PrFacts {
    pub is_draft: bool,
    /// When the PR was opened, in Unix seconds; `None` when unknown.
    pub created_at: Option<i64>,
}

/// What the PR box says while a review of the PR's `head` would start
/// but waits for GitHub's rate limit until `until`, else `None`.
/// `latest` is the PR's latest review. Like the server's `due`, a draft
/// in a repository that reviews only non-drafts, or a PR opened before
/// auto-reviews were turned on or at an unknown time, gets no review
/// and so no note.
fn rate_limit_wait(
    until: Option<i64>,
    now: i64,
    settings: Option<&RepoSettings>,
    pr: PrFacts,
    latest: Option<&AutoReviewEntry>,
    head: Option<&str>,
) -> Option<String> {
    let until = until.filter(|&t| t > now)?;
    let settings = settings.filter(|s| match s.auto_review {
        AutoReview::Off => false,
        AutoReview::NonDraft => !pr.is_draft,
        AutoReview::IncludingDrafts => true,
    })?;
    let new = match (settings.auto_review_since, pr.created_at) {
        (None, _) => false,
        (Some(since), Some(created_at)) => created_at >= since,
        // The server skips a PR whose creation time it doesn't know.
        (Some(_), None) => false,
    };
    if !new {
        return None;
    }
    let due = match latest {
        None => true,
        Some(r) if matches!(r.state, AutoReviewState::Queued | AutoReviewState::Running) => false,
        // The server skips a head that any earlier review covered; only
        // the latest review reaches the page, so a PR pushed back to an
        // older reviewed commit still gets the note.
        Some(r) => settings.rereview_on_push && head.is_some_and(|h| h != r.head_oid),
    };
    due.then(|| {
        format!(
            "Auto-reviews wait for GitHub's rate limit until {}.",
            crate::topbar::hm(until)
        )
    })
}

/// The section of the sidebar of one of the viewer's open PRs: how its
/// latest review went, and a button that asks for another. `head` is the
/// PR's latest synced commit.
#[component]
pub fn PrSection(
    key: PrKey,
    #[prop(into)] head: Signal<Option<String>>,
    #[prop(into)] pr: Signal<PrFacts>,
) -> impl IntoView {
    let updates = expect_context::<Updates>();
    let reviews = {
        let key = key.clone();
        LocalResource::new(move || {
            updates.agents.track();
            updates.auto_reviews.track();
            let key = key.clone();
            async move { api::pr_auto_reviews(&key).await }
        })
    };
    // Whether the repository reviews PRs by itself, for the rate limit's
    // note; without them, no note.
    let settings = {
        let repo = key.repo.clone();
        LocalResource::new(move || {
            updates.repo_settings.track();
            let repo = repo.clone();
            async move { api::repo_settings(&repo).await.ok() }
        })
    };
    let wait = move || {
        let now = (js_sys::Date::now() / 1000.0) as i64;
        let latest = reviews
            .get()
            .and_then(Result::ok)
            .and_then(|list| list.into_iter().next());
        let settings = settings.get().flatten();
        rate_limit_wait(
            updates.sync.with(|s| s.reviews_paused_until),
            now,
            settings.as_ref(),
            pr.get(),
            latest.as_ref(),
            head.get().as_deref(),
        )
        .map(|text| view! { <p class="muted auto-review-wait">{text}</p> })
    };
    let error = RwSignal::new(None::<String>);
    // A request on its way, so a second click doesn't send another.
    let sending = RwSignal::new(false);
    let send = move |cancel: Option<i64>, key: PrKey| {
        if sending.get_untracked() {
            return;
        }
        sending.set(true);
        error.set(None);
        leptos::task::spawn_local(async move {
            let done = match cancel {
                Some(id) => api::cancel_auto_review(id).await,
                None => api::ask_auto_review(&key).await,
            };
            sending.set(false);
            if let Err(e) = done {
                error.set(Some(e));
            }
            reviews.refetch();
        });
    };
    let body = move || {
        let latest = match reviews.get() {
            None => return view! { <p class="muted">"Loading…"</p> }.into_any(),
            Some(Err(e)) => return view! { <p class="error">{e}</p> }.into_any(),
            Some(Ok(list)) => list.into_iter().next(),
        };
        let now = (js_sys::Date::now() / 1000.0) as i64;
        let key = key.clone();
        let Some(r) = latest else {
            return view! {
                <p class="muted">"Not reviewed yet."</p>
                <div class="form-buttons">
                    <button type="button" prop:disabled=move || sending.get()
                        on:click=move |_| send(None, key.clone())>"Review now"</button>
                </div>
            }
            .into_any();
        };
        let short = r.head_oid.chars().take(8).collect::<String>();
        let active = matches!(r.state, AutoReviewState::Queued | AutoReviewState::Running);
        let queued = r.state == AutoReviewState::Queued;
        let mut meta = Vec::new();
        // Nothing's spent before it starts, and little early on.
        if !active || r.cost > 0.0 {
            meta.push(cost(r.cost, r.cost_unit));
        }
        meta.push(match r.finished_at {
            Some(t) if !active => ago(now, t),
            _ if queued => format!("{} {}", queued_verb(&r), ago(now, r.started_at)),
            _ => format!("started {}", ago(now, r.started_at)),
        });
        let moved = !active && head.get().is_some_and(|h| h != r.head_oid);
        let session = (active && r.session.is_some()).then(|| {
            view! { <a class="auto-review-session" href=page_hash(r.id)>"Open session"</a> }
        });
        // While reviews pause, a queued due review waits for the pause,
        // but one asked for starts despite it: asking takes it over.
        let paused = queued
            .then(|| paused_note(&r, updates.sync.with(|s| s.reviews_paused_until), now))
            .flatten();
        let buttons = if active {
            let id = r.id;
            let ask = paused.is_some().then(|| {
                let key = key.clone();
                view! {
                    <button type="button" prop:disabled=move || sending.get()
                        on:click=move |_| send(None, key.clone())>"Review now"</button>
                }
            });
            view! {
                {session}
                {ask}
                <button type="button" prop:disabled=move || sending.get()
                    on:click=move |_| send(Some(id), key.clone())>"Cancel"</button>
            }
            .into_any()
        } else {
            view! {
                <button type="button" prop:disabled=move || sending.get()
                    on:click=move |_| send(None, key.clone())>"Review again"</button>
            }
            .into_any()
        };
        view! {
            <p class="auto-review-state">
                {badge(&r)}
                // The commit it reviews, not its session.
                <span class="muted">
                    "commit " <code>{short}</code>
                    {meta.into_iter().map(|m| format!(" · {m}")).collect::<String>()}
                </span>
            </p>
            {r.error.clone().map(|e| view! { <p class="muted auto-review-error">{e}</p> })}
            {queued.then(|| {
                let note = paused
                    .unwrap_or_else(|| "Waits for one of the running reviews to end.".into());
                view! { <p class="muted">{note}</p> }
            })}
            {moved.then(|| view! { <p class="muted">"A newer version was pushed since."</p> })}
            <div class="form-buttons">{buttons}</div>
        }
        .into_any()
    };
    view! {
        <section class="auto-review-box">
            <h2>"Auto-review"</h2>
            {body}
            {wait}
            {move || error.get().map(|e| view! { <p class="error">{e}</p> })}
        </section>
    }
}

#[cfg(test)]
mod tests {
    use grenadine_core::api::CostUnit;

    use super::*;

    #[test]
    fn only_unposted_reviews_wait_on_the_user() {
        assert_eq!(
            state_class(AutoReviewState::Unposted),
            "agent-status attention"
        );
        assert_eq!(state_class(AutoReviewState::Queued), "agent-status waiting");
    }

    #[test]
    fn queued_reviews_say_what_they_wait_for() {
        let due = review("a", AutoReviewState::Queued);
        let asked = AutoReviewEntry {
            manual: true,
            ..due.clone()
        };
        assert_eq!(queued_verb(&due), "queued");
        assert_eq!(queued_verb(&asked), "asked");
        assert_eq!(
            paused_note(&due, Some(1000), 100).as_deref(),
            Some("Waits for GitHub's rate limit until 00:16, then for a free slot.")
        );
        // Not past the reset, nor when nothing pauses, nor for one asked
        // for, which starts despite a pause.
        assert_eq!(paused_note(&due, Some(100), 100), None);
        assert_eq!(paused_note(&due, None, 100), None);
        assert_eq!(paused_note(&asked, Some(1000), 100), None);
    }

    fn review(head: &str, state: AutoReviewState) -> AutoReviewEntry {
        AutoReviewEntry {
            id: 1,
            key: PrKey {
                repo: "o/n".into(),
                number: 2,
            },
            title: "t".into(),
            url: "u".into(),
            head_oid: head.into(),
            state,
            manual: false,
            session: None,
            status: None,
            started_at: 0,
            finished_at: None,
            cost: 0.0,
            cost_unit: CostUnit::Usd,
            error: None,
            same_as: None,
        }
    }

    #[test]
    fn rate_limit_waits() {
        let on = RepoSettings {
            auto_review: AutoReview::NonDraft,
            rereview_on_push: true,
            auto_review_since: Some(50),
            ..RepoSettings::default()
        };
        let posted = review("a", AutoReviewState::Posted);
        let pr = PrFacts {
            is_draft: false,
            created_at: Some(60),
        };
        let wait = |until, settings: &RepoSettings, latest: Option<&AutoReviewEntry>, head| {
            rate_limit_wait(until, 100, Some(settings), pr, latest, Some(head))
        };
        // A new head, or a PR never reviewed, waits.
        assert_eq!(
            wait(Some(1000), &on, Some(&posted), "b").as_deref(),
            Some("Auto-reviews wait for GitHub's rate limit until 00:16.")
        );
        assert!(wait(Some(1000), &on, None, "b").is_some());
        // Not past the reset, nor when nothing pauses.
        assert!(wait(Some(100), &on, Some(&posted), "b").is_none());
        assert!(wait(None, &on, Some(&posted), "b").is_none());
        // Not when the head was reviewed, or a review is on its way.
        assert!(wait(Some(1000), &on, Some(&posted), "a").is_none());
        let running = review("a", AutoReviewState::Running);
        assert!(wait(Some(1000), &on, Some(&running), "b").is_none());
        // Not when the repository wouldn't review it.
        let once = RepoSettings {
            rereview_on_push: false,
            ..on.clone()
        };
        assert!(wait(Some(1000), &once, Some(&posted), "b").is_none());
        assert!(wait(Some(1000), &once, None, "b").is_some());
        let off = RepoSettings {
            auto_review: AutoReview::Off,
            ..on.clone()
        };
        assert!(wait(Some(1000), &off, None, "b").is_none());
        assert!(rate_limit_wait(Some(1000), 100, None, pr, None, Some("b")).is_none());
        // Nor for a draft in a repository that reviews only non-drafts.
        let draft = PrFacts {
            is_draft: true,
            ..pr
        };
        assert!(rate_limit_wait(Some(1000), 100, Some(&on), draft, None, Some("b")).is_none());
        let drafts = RepoSettings {
            auto_review: AutoReview::IncludingDrafts,
            ..on.clone()
        };
        assert!(rate_limit_wait(Some(1000), 100, Some(&drafts), draft, None, Some("b")).is_some());
        // Nor for a PR opened before auto-reviews were turned on, or at an
        // unknown time.
        let old = PrFacts {
            created_at: Some(40),
            ..pr
        };
        assert!(rate_limit_wait(Some(1000), 100, Some(&on), old, None, Some("b")).is_none());
        let unknown = PrFacts {
            created_at: None,
            ..pr
        };
        assert!(rate_limit_wait(Some(1000), 100, Some(&on), unknown, None, Some("b")).is_none());
        let never = RepoSettings {
            auto_review_since: None,
            ..on.clone()
        };
        assert!(wait(Some(1000), &never, None, "b").is_none());
    }
}
