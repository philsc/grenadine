//! The settings that apply everywhere rather than to one repository:
//! the theme, what tool rows show, how PR and transcript times read and
//! which commands prompts don't suggest live in the browser's local
//! storage, so they carry over between sessions on the same machine.
//! Whether pushes onto a session's PR ask first is kept on the server,
//! which asks, so it holds with no page open and on every machine. So is
//! the list of repositories.

use grenadine_core::api::{ApprovePrPushes, CloneInfo, GlobalSettings as ServerSettings};
use leptos::prelude::*;
use leptos::task::spawn_local;

use crate::settings::GearIcon;
use crate::theme::{self, Theme};
use crate::timestamps::{self, Timestamps};
use crate::tool_summaries::{self, ToolSummaries};
use crate::{Updates, api};

/// The global settings, provided once from `App`.
#[derive(Clone, Copy)]
pub(crate) struct GlobalSettings {
    pub(crate) theme: RwSignal<Theme>,
    pub(crate) tool_summaries: RwSignal<ToolSummaries>,
    pub(crate) timestamps: RwSignal<Timestamps>,
    /// The commands left out of a prompt's suggestions, as typed.
    pub(crate) hidden_commands: RwSignal<String>,
}

/// Loads the persisted settings into signals; writes to them apply at
/// once and are saved.
pub(crate) fn provide() -> GlobalSettings {
    GlobalSettings {
        theme: theme::signal(),
        tool_summaries: tool_summaries::signal(),
        timestamps: timestamps::signal(),
        hidden_commands: crate::slash::hidden_signal(),
    }
}

/// The gear at the top bar's right end, which opens the settings dialog.
#[component]
pub fn GlobalSettingsButton(open: RwSignal<bool>) -> impl IntoView {
    view! {
        <button
            class="icon global-settings-button"
            title="Settings"
            aria-label="Settings"
            on:click=move |_| open.set(true)
        >
            <GearIcon />
        </button>
    }
}

/// The global settings while `open`: a modal dialog that Escape, the
/// close button or a click beside it closes. Changes apply instantly.
#[component]
pub fn GlobalSettingsDialog(open: RwSignal<bool>) -> impl IntoView {
    move || open.get().then(|| view! { <Dialog open=open /> })
}

#[component]
fn Dialog(open: RwSignal<bool>) -> impl IntoView {
    let settings = expect_context::<GlobalSettings>();
    let close = move || open.set(false);

    let dialog = NodeRef::<leptos::html::Dialog>::new();
    Effect::new(move || {
        if let Some(d) = dialog.get()
            && !d.open()
        {
            let _ = d.show_modal();
        }
    });

    view! {
        <dialog
            class="settings-dialog"
            node_ref=dialog
            aria-label="Settings"
            on:close=move |_| close()
            // The dialog has no padding of its own, so a click on it
            // rather than on its content is on the backdrop.
            on:click=move |ev| {
                if ev.target() == ev.current_target() {
                    close();
                }
            }
        >
            <div class="settings-dialog-content">
                <header>
                    <h2>"Settings"</h2>
                    <button class="icon" title="Close" aria-label="Close" on:click=move |_| close()>
                        "×"
                    </button>
                </header>
                <div class="settings-dialog-body">
                    <fieldset class="settings-fields">
                        <label>"Theme"
                            <select
                                prop:value=move || settings.theme.get().as_str()
                                on:change=move |ev| {
                                    settings.theme.set(Theme::parse(&event_target_value(&ev)))
                                }
                            >
                                <option value="auto">"Auto"</option>
                                <option value="light">"Light"</option>
                                <option value="dark">"Dark"</option>
                            </select>
                        </label>
                        <label>"Tool summaries"
                            <select
                                prop:value=move || settings.tool_summaries.get().as_str()
                                on:change=move |ev| {
                                    settings
                                        .tool_summaries
                                        .set(ToolSummaries::parse(&event_target_value(&ev)))
                                }
                            >
                                <option value="input">"Input"</option>
                                <option value="description">"Description"</option>
                            </select>
                        </label>
                        <label>"Timestamps"
                            <select
                                prop:value=move || settings.timestamps.get().as_str()
                                on:change=move |ev| {
                                    settings.timestamps.set(Timestamps::parse(&event_target_value(&ev)))
                                }
                            >
                                <option value="relative">"Relative"</option>
                                <option value="absolute">"Absolute"</option>
                            </select>
                        </label>
                        <label>"Hidden commands"
                            <textarea
                                rows="3"
                                prop:value=move || settings.hidden_commands.get()
                                on:input=move |ev| {
                                    settings.hidden_commands.set(event_target_value(&ev))
                                }
                            ></textarea>
                        </label>
                        <p class="hint muted">
                            "Left out of the suggestions when a prompt starts with /: names \
                             separated by spaces or commas."
                        </p>
                        <PrPushesField />
                    </fieldset>
                    <Repositories />
                </div>
            </div>
        </dialog>
    }
}

/// What to confirm before `clone` is taken off the list.
fn remove_text(clone: &CloneInfo) -> String {
    let mut text = format!(
        "Remove {}? Its clone on disk stays, and adding it again brings everything back.",
        clone.repo
    );
    if clone.sessions > 0 {
        let (sessions, they) = match clone.sessions {
            1 => ("1 session".to_owned(), "it"),
            n => (format!("{n} sessions"), "they"),
        };
        text.push_str(&format!(
            "\n\nIt has {sessions}. Until you add the repository again, {they} can't land work \
             or be deleted."
        ));
    }
    text
}

/// The server's list of repositories. Adding and removing apply at once.
#[component]
fn Repositories() -> impl IntoView {
    let updates = expect_context::<Updates>();
    let clones = LocalResource::new(move || {
        updates.repos.track();
        // For the number of sessions.
        updates.agents.track();
        api::clones()
    });
    let spec = RwSignal::new(String::new());
    let error = RwSignal::new(None::<String>);
    // Whether a change is on its way.
    let busy = RwSignal::new(false);
    let add = move |ev: web_sys::SubmitEvent| {
        ev.prevent_default();
        if busy.get_untracked() {
            return;
        }
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            match api::add_clone(spec.get_untracked()).await {
                Ok(()) => spec.set(String::new()),
                Err(e) => error.set(Some(e)),
            }
            busy.set(false);
        });
    };
    let remove = move |clone: &CloneInfo| {
        if !window()
            .confirm_with_message(&remove_text(clone))
            .unwrap_or(false)
        {
            return;
        }
        let repo = clone.repo.clone();
        busy.set(true);
        error.set(None);
        spawn_local(async move {
            if let Err(e) = api::remove_clone(&repo).await {
                error.set(Some(e));
            }
            busy.set(false);
        });
    };
    view! {
        <section class="settings-repos" aria-label="Repositories">
            <h3>"Repositories"</h3>
            {move || match clones.get() {
                None => view! { <p class="muted">"Loading…"</p> }.into_any(),
                Some(Err(e)) => view! { <p class="error">{e}</p> }.into_any(),
                Some(Ok(list)) => view! {
                    <ul>
                        {list.into_iter().map(|clone| {
                            let label = format!("Remove {}", clone.repo);
                            let mut path = clone.path.clone();
                            if clone.remote != "origin" {
                                path = format!("{path}:{}", clone.remote);
                            }
                            view! {
                                <li>
                                    <div class="settings-repo">
                                        <span>{clone.repo.clone()}</span>
                                        <span class="hint muted">{path}</span>
                                        {clone.error.clone().map(|e| view! { <span class="error">{e}</span> })}
                                    </div>
                                    <button
                                        aria-label=label
                                        disabled=move || busy.get()
                                        on:click=move |_| remove(&clone)
                                    >"Remove"</button>
                                </li>
                            }
                        }).collect_view()}
                    </ul>
                }.into_any(),
            }}
            {move || error.get().map(|e| view! { <p class="error" role="alert">{e}</p> })}
            <form on:submit=add>
                <input
                    type="text"
                    aria-label="Path of a clone"
                    placeholder="Path of a clone, e.g. ~/repos/project"
                    spellcheck="false"
                    autocapitalize="off"
                    prop:value=move || spec.get()
                    on:input=move |ev| spec.set(event_target_value(&ev))
                />
                <button
                    type="submit"
                    disabled=move || busy.get() || spec.with(|s| s.trim().is_empty())
                >"Add"</button>
            </form>
            <p class="hint muted">
                "A local clone on the server's machine. Its remote origin says which GitHub \
                 repository it is; add :NAME to the path to use another remote."
            </p>
        </section>
    }
}

/// The server's "Approve PR pushes" setting, saved as soon as it's
/// picked.
#[component]
fn PrPushesField() -> impl IntoView {
    let updates = expect_context::<Updates>();
    let loaded = LocalResource::new(move || {
        updates.global_settings.track();
        api::global_settings()
    });
    // What was picked last, shown until the server's answer comes back.
    let picked = RwSignal::new(None::<ApprovePrPushes>);
    let error = RwSignal::new(None::<String>);
    // Whether a save is on its way. The dropdown waits for it, so two
    // quick picks can't reach the server in the other order.
    let saving = RwSignal::new(false);
    // A value saved since, here or on another page, replaces it.
    Effect::new(move || {
        if let Some(Ok(_)) = loaded.get() {
            picked.set(None);
        }
    });
    let value = move || {
        picked.get().or_else(|| match loaded.get() {
            Some(Ok(s)) => Some(s.approve_pr_pushes),
            _ => None,
        })
    };
    let save = move |approve_pr_pushes: ApprovePrPushes| {
        picked.set(Some(approve_pr_pushes));
        error.set(None);
        saving.set(true);
        spawn_local(async move {
            // The other settings are kept as the server has them.
            let mut settings = match loaded.get_untracked() {
                Some(Ok(s)) => s,
                _ => ServerSettings::default(),
            };
            settings.approve_pr_pushes = approve_pr_pushes;
            if let Err(e) = api::set_global_settings(&settings).await {
                picked.set(None);
                error.set(Some(e));
            }
            saving.set(false);
        });
    };
    view! {
        <label>"Approve PR pushes"
            <select
                prop:value=move || value().map(ApprovePrPushes::as_str).unwrap_or_default()
                prop:disabled=move || value().is_none() || saving.get()
                on:change=move |ev| save(ApprovePrPushes::parse(&event_target_value(&ev)))
            >
                <option value="always_ask">"Always ask"</option>
                <option value="unless_mine">"Ask unless my PR"</option>
                <option value="never_ask">"Never ask"</option>
            </select>
        </label>
        <p class="hint muted">
            "When a session started from a PR opens or updates PRs on it, e.g. stacks onto it \
             or replaces its commits, and when a session adds commits to a PR it doesn't \
             manage or started from."
        </p>
        {move || match (error.get(), loaded.get()) {
            (Some(e), _) | (None, Some(Err(e))) => Some(view! { <p class="error">{e}</p> }),
            _ => None,
        }}
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn removing_mentions_the_sessions() {
        let clone = |sessions| CloneInfo {
            repo: "o/n".into(),
            path: "/n".into(),
            remote: "origin".into(),
            error: None,
            sessions,
        };
        assert!(!remove_text(&clone(0)).contains("session"));
        assert!(remove_text(&clone(1)).contains("It has 1 session. "));
        assert!(remove_text(&clone(3)).contains("It has 3 sessions. "));
    }
}
