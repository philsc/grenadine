//! How the times on PR comments and in transcripts read: relative, like
//! "5m ago", or absolute, like "10:34". Either way their full local time
//! is in their title. Status lines like "Synced 5m ago" stay relative.

use std::time::Duration;

use leptos::prelude::*;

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
/// instead of every tick.
#[derive(Clone, Copy)]
pub(crate) struct Clock {
    now: RwSignal<i64>,
    day: Memo<(i64, i64, i64)>,
}

impl Clock {
    /// The current Unix seconds, tracked, so a caller re-runs on each tick.
    pub(crate) fn now(self) -> i64 {
        self.now.get()
    }
}

fn now_secs() -> i64 {
    (js_sys::Date::now() / 1000.0) as i64
}

/// Starts the clock and provides it; called once from `App`.
pub(crate) fn provide_clock() {
    let now = RwSignal::new(now_secs());
    let handle = set_interval_with_handle(move || now.set(now_secs()), Duration::from_secs(30));
    on_cleanup(move || {
        if let Ok(h) = handle {
            h.clear();
        }
    });
    let day = Memo::new(move |_| crate::local_date(now.get()));
    provide_context(Clock { now, day });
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
/// the setting and the app's clock. Relative times follow every tick;
/// absolute ones only the day, so a long transcript's times don't all
/// re-render every 30 s for nothing.
pub(crate) fn text(secs: i64) -> impl Fn() -> String + Clone + Send + Sync + 'static {
    let clock = use_context::<Clock>();
    let choice = use_context::<GlobalSettings>().map(|s| s.timestamps);
    move || {
        let choice = choice.map_or(Timestamps::Relative, |c| c.get());
        let now = match (clock, choice) {
            (None, _) => now_secs(),
            (Some(c), Timestamps::Relative) => c.now.get(),
            (Some(c), Timestamps::Absolute) => {
                c.day.track();
                c.now.get_untracked()
            }
        };
        format(choice, now, secs)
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
