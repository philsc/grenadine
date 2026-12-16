//! How the times on PR comments and in transcripts read: relative, like
//! "5m ago", or absolute, like "10:34". Either way their full local time
//! is in their title. Status lines like "Synced 5m ago" stay relative.

use std::collections::HashMap;
use std::time::Duration;

use leptos::prelude::*;
use wasm_bindgen::{JsCast, closure::Closure};

use crate::global_settings::GlobalSettings;
use crate::inboxes::storage;

const KEY: &str = "timestamps";

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Timestamps {
    Relative,
    Absolute,
}

impl Timestamps {
    pub fn parse(s: &str) -> Timestamps {
        match s {
            "absolute" => Timestamps::Absolute,
            _ => Timestamps::Relative,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Timestamps::Relative => "relative",
            Timestamps::Absolute => "absolute",
        }
    }
}

/// The selected choice, persisted in localStorage.
pub fn signal() -> RwSignal<Timestamps> {
    let choice = RwSignal::new(
        storage()
            .and_then(|s| s.get_item(KEY).ok().flatten())
            .map_or(Timestamps::Relative, |v| Timestamps::parse(&v)),
    );
    Effect::new(move |_| {
        let choice = choice.get();
        if let Some(s) = storage() {
            let _ = s.set_item(KEY, choice.as_str());
        }
    });
    choice
}

/// The app's clock in Unix seconds, ticking so that relative times stay
/// fresh and all tick together. `day` is the local date it's on, so
/// absolute times, which only change when the day does, can follow that
/// instead of every tick. `seen` tells which times are in view, so that
/// relative times off-screen can skip the ticks.
#[derive(Clone, Copy)]
pub(crate) struct Clock {
    now: RwSignal<i64>,
    day: Memo<(i64, i64, i64)>,
    seen: StoredValue<Seen, LocalStorage>,
}

impl Clock {
    /// The current Unix seconds, tracked, so a caller re-runs on each tick.
    pub(crate) fn now(self) -> i64 {
        self.now.get()
    }

    /// Starts telling `visible` whether `el` is in view. Returns the id
    /// that `unwatch` takes, or `None` without an IntersectionObserver;
    /// `visible` then stays as it is.
    fn watch(self, el: &web_sys::Element, visible: RwSignal<bool>) -> Option<u32> {
        self.seen.try_update_value(|s| {
            let observer = s.observer.as_ref()?;
            let id = s.next;
            s.next = s.next.wrapping_add(1);
            s.ids.set(el, &id.into());
            s.watched.insert(id, (el.clone(), visible));
            observer.observe(el);
            Some(id)
        })?
    }

    /// Stops watching the element that `watch` returned `id` for.
    fn unwatch(self, id: u32) {
        self.seen.try_update_value(|s| {
            if let Some((el, _)) = s.watched.remove(&id) {
                s.ids.delete(&el);
                if let Some(observer) = &s.observer {
                    observer.unobserve(&el);
                }
            }
        });
    }
}

/// The times that are watched for being in view, all through one
/// IntersectionObserver: `ids` maps each element to its id in `watched`,
/// which holds its visible flag.
struct Seen {
    observer: Option<web_sys::IntersectionObserver>,
    _on_change: Option<Closure<dyn FnMut(js_sys::Array)>>,
    ids: js_sys::Map,
    watched: HashMap<u32, (web_sys::Element, RwSignal<bool>)>,
    next: u32,
}

fn now_secs() -> i64 {
    (js_sys::Date::now() / 1000.0) as i64
}

/// Starts the clock and provides it; called once from `App`.
pub(crate) fn provide_clock() {
    let now = RwSignal::new(now_secs());
    let handle = set_interval_with_handle(move || now.set(now_secs()), Duration::from_secs(30));
    let day = Memo::new(move |_| crate::local_date(now.get()));
    let seen = StoredValue::new_local(Seen {
        observer: None,
        _on_change: None,
        ids: js_sys::Map::new(),
        watched: HashMap::new(),
        next: 0,
    });
    // The viewport is the root, so a time scrolled out of the transcript
    // or the PR page, or inside a closed <details>, isn't in view.
    let on_change = Closure::<dyn FnMut(js_sys::Array)>::new(move |entries: js_sys::Array| {
        let changes: Vec<_> = seen
            .try_with_value(|s| {
                entries
                    .iter()
                    .filter_map(|e| e.dyn_into::<web_sys::IntersectionObserverEntry>().ok())
                    .filter_map(|e| {
                        let id = s.ids.get(&e.target()).as_f64()? as u32;
                        let (_, visible) = s.watched.get(&id)?;
                        Some((*visible, e.is_intersecting()))
                    })
                    .collect()
            })
            .unwrap_or_default();
        for (visible, now) in changes {
            visible.set(now);
        }
    });
    if let Ok(observer) = web_sys::IntersectionObserver::new(on_change.as_ref().unchecked_ref()) {
        seen.update_value(|s| {
            s.observer = Some(observer);
            s._on_change = Some(on_change);
        });
    }
    on_cleanup(move || {
        if let Ok(h) = handle {
            h.clear();
        }
        seen.try_with_value(|s| {
            if let Some(observer) = &s.observer {
                observer.disconnect();
            }
        });
    });
    provide_context(Clock { now, day, seen });
}

/// The app's clock that `provide_clock` started.
pub(crate) fn clock() -> Clock {
    expect_context::<Clock>()
}

/// `secs` as `choice` words it at `now`.
fn format(choice: Timestamps, now: i64, secs: i64) -> String {
    match choice {
        Timestamps::Relative => crate::ago(now, secs),
        Timestamps::Absolute => crate::short_local_time(now, secs),
    }
}

/// `secs` (Unix seconds) as the Timestamps setting words it, following
/// the setting and the app's clock. Relative times follow every tick
/// while `visible`, and catch up when they come into view; absolute ones
/// only follow the day. So a long transcript's times don't all re-render
/// every 30 s for nothing.
fn text(secs: i64, visible: RwSignal<bool>) -> impl Fn() -> String + Send + Sync + 'static {
    let clock = use_context::<Clock>();
    let choice = use_context::<GlobalSettings>().map(|s| s.timestamps);
    move || {
        let choice = choice.map_or(Timestamps::Relative, |c| c.get());
        let now = match (clock, choice) {
            (None, _) => now_secs(),
            (Some(c), Timestamps::Relative) if visible.get() => c.now.get(),
            (Some(c), Timestamps::Relative) => c.now.get_untracked(),
            (Some(c), Timestamps::Absolute) => {
                c.day.track();
                c.now.get_untracked()
            }
        };
        format(choice, now, secs)
    }
}

/// `secs` (Unix seconds) as a `<time>` that the Timestamps setting words,
/// like "5m ago" or "10:34", with its full local time as the title.
#[component]
pub(crate) fn Stamp(secs: i64, #[prop(optional)] class: &'static str) -> impl IntoView {
    // In view until the observer says otherwise, so a time is never stale
    // when it first shows.
    let visible = RwSignal::new(true);
    let node = NodeRef::<leptos::html::Time>::new();
    if let Some(clock) = use_context::<Clock>() {
        Effect::new(move |_| {
            let Some(el) = node.get() else {
                return;
            };
            if let Some(id) = clock.watch(&el, visible) {
                on_cleanup(move || clock.unwatch(id));
            }
        });
    }
    view! {
        <time
            class=(!class.is_empty()).then_some(class)
            datetime=crate::iso_datetime(secs)
            title=crate::local_datetime(secs)
            node_ref=node
        >
            {text(secs, visible)}
        </time>
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_round_trips() {
        for choice in [Timestamps::Relative, Timestamps::Absolute] {
            assert_eq!(Timestamps::parse(choice.as_str()), choice);
        }
    }

    #[test]
    fn parse_unknown_is_relative() {
        assert_eq!(Timestamps::parse(""), Timestamps::Relative);
        assert_eq!(Timestamps::parse("Absolute"), Timestamps::Relative);
    }

    #[test]
    fn formats() {
        let now = crate::rfc3339_secs("2026-11-10T18:34:06Z").unwrap();
        let then = crate::rfc3339_secs("2026-11-10T18:04:00Z").unwrap();
        assert_eq!(format(Timestamps::Relative, now, then), "30m ago");
        assert_eq!(format(Timestamps::Absolute, now, then), "18:04");
    }
}
