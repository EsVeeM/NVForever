//! The ray-traced lighting row (#3009) [design]: the player's switch for what was, until now,
//! behind developer aids alone, an engineering choice of NVForever's, not the original game's.
//! One row under Graphics > Lighting and Effects, **off in every preset** (the maintainer's
//! defaults do not change), read once at the start like Physical lighting
//! (`settings::physical_pbr_after_ini`): the command line's (`--graphics-only`), then the INI's
//! stored row ([`decide`]).
//!
//! **Ray-traced bounce light** (`rt-bounce-light`): the bounce light solved under each interior's
//! loading screen with live updates and the Pip-Boy light's bounce (rtgi_volume/entry.rs, the full
//! transient lane). Not under Physical lighting (greyed there by the shared rule, nvf_settings_layout
//! `NEEDS_CHOICE`; the entry not made: rtgi_volume/entry.rs `wanted_of`).
//!
//! **The developer aids still win** in a build with them (dev_aids.rs): an aid that is set
//! decides its own value whatever the row says, as before; one that is not set leaves it to the
//! row ([`aid_or`]). In a build without them every aid reads as not set, so the row
//! alone decides. The developer keys (F7, F8) and the debug line exist only in a build with
//! the aids.
//!
//! **The device's answer** comes late, once the renderer can ask it (the entry's stage one): it is
//! kept here for the run ([`heard`]), never written, and the page greys the row where the device
//! refused the bounce light, with a short reason ([`status_of`]), **while
//! the row is off** ([`refused_status`]): it cannot be turned on on that device. A row the device
//! refused while it is on stays live, so it can always be turned off from the menu (a greyed row
//! takes no edit), and its note says the refusal ([`refused_note`]); once off it greys. Before an
//! answer (the row off at this start, or not asked yet) the row is live.

use crate::graphics::Graphics;
use bevy::prelude::*;
use nvf_play::settings::{add_setting, set_disabled_status, set_note_now, GivenSwitches, Setting};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::OnceLock;

/// The row's key.
pub(crate) const BOUNCE_KEY: &str = "rt-bounce-light";
/// The command-line switch the row weighs against the INI at the start.
pub(crate) const SWITCHES: &str = "--graphics-only";

/// The row's note (within the page's budget, `nvf_play::settings::NOTE_BUDGET`). It holds in both
/// lightings: the entry is not made under Physical lighting (rtgi_volume/entry.rs `wanted_of`),
/// which it says.
pub(crate) const BOUNCE_NOTE: &str = "On: lamp and Pip-Boy light bounce around rooms. Needs ray tracing. Not with Physical lighting yet. Takes effect at the next start.";

/// The run's choice of the row, fixed at the start; every preset's (the default) is nothing
/// ray-traced.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Choice {
    pub(crate) bounce: bool,
}

impl Choice {
    /// The choice the rows' values stand for.
    pub(crate) fn of(g: &Graphics) -> Choice {
        Choice { bounce: g.rt_bounce_light }
    }

    /// Whether anything ray-traced runs for it: the bounce light.
    pub(crate) fn any(&self) -> bool {
        self.bounce
    }

    /// For the start's line, under Physical lighting (`physical`) or not: the bounce light is not
    /// made there (rtgi_volume/entry.rs `wanted_of`).
    pub(crate) fn words(&self, physical: bool) -> &'static str {
        match (self.any(), physical) {
            (false, _) => "off",
            (true, false) => "bounce light on",
            (true, true) => "bounce light on, held back under Physical lighting",
        }
    }
}

static CHOICE: OnceLock<Choice> = OnceLock::new();

/// Fix the run's choice (main.rs, before any of the features is added). A second call with
/// another choice is said and ignored: the rows take effect at the next start.
pub(crate) fn set(choice: Choice) {
    if CHOICE.set(choice).is_err() && CHOICE.get() != Some(&choice) {
        warn!("ray-traced lighting: already fixed for this run; the setting takes effect at the next start");
    }
}

/// The run's choice; nothing ray-traced before [`set`] (tests, a run without play).
pub(crate) fn choice() -> Choice {
    CHOICE.get().copied().unwrap_or_default()
}

/// The run's choice from the row's command-line value (`g`, `--graphics-only`) and the INI's
/// stored row, by the settings' own precedence (`nvf_play::settings::after_ini`, as
/// `apply_stored` decides at PostStartup). `given`: the switches a `--play` run was given (`None`:
/// no settings page, the INI is not read).
pub(crate) fn decide(g: &Graphics, given: Option<&GivenSwitches>) -> Choice {
    let line = Choice::of(g);
    let Some(given) = given else { return line };
    let stored = crate::settings::stored_at_start(BOUNCE_KEY).and_then(|v| nvf_play::settings::parse_switch(&v));
    Choice { bounce: nvf_play::settings::switch_after_ini(line.bounce, stored, given, SWITCHES) }
}

/// A switch decided by its aid where it is set (on when it reads `on`, as the aid always did),
/// else by the row's value.
pub(crate) fn aid_or(aid: Option<String>, on: &str, row: bool) -> bool {
    aid.map_or(row, |v| v == on)
}

/// The device's answer to the bounce light, as the page greys the row.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Answer {
    /// Not asked in this run (the row off at the start, the renderer not there yet), or the
    /// refusal is not the device's (the lighting hook): the row live.
    Unknown = 0,
    Admitted = 1,
    /// The device has no ray queries.
    NoRayTracing = 2,
    /// A limit, the layout or a format short (or a test aid's refusal).
    Short = 3,
}

impl Answer {
    fn of(v: u8) -> Answer {
        match v {
            1 => Answer::Admitted,
            2 => Answer::NoRayTracing,
            3 => Answer::Short,
            _ => Answer::Unknown,
        }
    }

    /// A refusal of `device` (`Err`): no ray tracing where it has no ray queries, else short.
    pub(crate) fn of_result(answer: &Result<(), impl Sized>, ray_queries: bool) -> Answer {
        match (answer, ray_queries) {
            (Ok(()), _) => Answer::Admitted,
            (Err(_), false) => Answer::NoRayTracing,
            (Err(_), true) => Answer::Short,
        }
    }
}

/// The entry's stage one's answer (rtgi_volume/entry/device.rs).
static ANSWER: AtomicU8 = AtomicU8::new(0);

/// Keep the device's answer for the run's page (nothing is written).
pub(crate) fn heard(answer: Answer) {
    ANSWER.store(answer as u8, Ordering::Relaxed);
}

fn answer() -> Answer {
    Answer::of(ANSWER.load(Ordering::Relaxed))
}

/// What a row says in place of its value while the device refused its feature; none while it was
/// admitted or not asked.
pub(crate) fn status_of(answer: Answer) -> Option<&'static str> {
    match answer {
        Answer::NoRayTracing => Some("No ray tracing on this GPU"),
        Answer::Short => Some("Not supported on this GPU"),
        Answer::Unknown | Answer::Admitted => None,
    }
}

/// What a row of a refused feature says in place of its value ([`status_of`]), greying it: only
/// while the row is off (`on` false), so a player cannot turn it on on a device that refused it.
/// While it is on the row stays live: a greyed row takes no edit (nvf_play `settings::pick`,
/// `flip`), and a row stored on would otherwise stay on, refused again at every start, with no
/// way to turn it off in the game. Its note says the refusal then ([`refused_note`]).
pub(crate) fn refused_status(answer: Answer, on: bool) -> Option<&'static str> {
    if on { None } else { status_of(answer) }
}

/// The note of a row that is on while the device refused its feature ([`refused_status`]):
/// the reason, and that the row can be turned off but not on again (our words).
pub(crate) const REFUSED_NOTE: &str = "{why}, so this does nothing. It can be turned off, not on again.";

/// [`REFUSED_NOTE`] for a refused row that is `on`, in the language shown; `None` (the row's own
/// note) while it is off or the feature was not refused.
pub(crate) fn refused_note(answer: Answer, on: bool) -> Option<String> {
    let why = status_of(answer).filter(|_| on)?;
    Some(fnv_util::words::trf(REFUSED_NOTE, &[("why", &fnv_util::words::tr(why))]))
}

/// Whether the row is on in `w`; off where the graphics state is not there.
fn bounce_on(w: &World) -> bool {
    w.get_resource::<Graphics>().is_some_and(|g| g.rt_bounce_light)
}

/// Whether `device` was made with ray queries (the refusal's kind).
pub(crate) fn has_ray_queries(device: &wgpu::Device) -> bool {
    device.features().contains(wgpu::Features::EXPERIMENTAL_RAY_QUERY)
}

/// The row, in the Graphics group (settings.rs), greyed while it is off and the device refused the
/// bounce light in this run ([`refused_status`], the reason in its note while on,
/// [`refused_note`]); the shared rule (nvf_settings_layout `NEEDS_CHOICE`) greys it while Physical
/// lighting is on.
pub(crate) fn add_rows(app: &mut App, group: &'static str) {
    add_setting(
        app,
        Setting {
            key: BOUNCE_KEY,
            group,
            label: "Ray-traced bounce light",
            note: BOUNCE_NOTE,
            switches: SWITCHES,
            get: |w| w.resource::<Graphics>().rt_bounce_light,
            set: |w, on| w.resource_mut::<Graphics>().rt_bounce_light = on,
            slider: None,
        },
    );
    // Read once at the start ([`set`], the run's [`choice`]): a change takes effect at the next
    // start, as the note says.
    nvf_play::settings::set_applies_at_start(app, BOUNCE_KEY);
    set_disabled_status(app, BOUNCE_KEY, |w| refused_status(answer(), bounce_on(w)));
    set_note_now(app, BOUNCE_KEY, |w| refused_note(answer(), bounce_on(w)));
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::graphics::Preset;

    /// No preset turns anything ray-traced on.
    #[test]
    fn every_preset_keeps_the_rows_off() {
        for p in [Preset::Vanilla, Preset::Enhanced] {
            let g = Graphics::preset(p);
            let c = Choice::of(&g);
            assert!(!c.bounce, "{p:?}");
            assert!(!c.any(), "{p:?}");
            assert_eq!(c, Choice::default(), "{p:?}");
            assert_eq!(Graphics::preset(p).switch(BOUNCE_KEY).map(|b| *b), Some(false), "{p:?}");
        }
        // The quality presets set none of them.
        for (_, row, _) in crate::quality::OWN {
            assert_ne!(row, BOUNCE_KEY);
        }
        for m in crate::quality::MAPPED {
            assert_ne!(m.row, BOUNCE_KEY);
        }
    }

    #[test]
    fn the_command_line_names_each_row() {
        let g = Graphics::only(&["rt-bounce-light".into()]).expect("keys");
        assert_eq!(Choice::of(&g), Choice { bounce: true });
        assert!(g.describe().contains("ray-traced bounce light"));
        // No play: the command line's alone.
        assert_eq!(decide(&g, None), Choice::of(&g));
    }

    /// The start line names the bounce light only with it on.
    #[test]
    fn the_start_line_names_the_choice() {
        assert_eq!(Choice { bounce: false }.words(false), "off");
        assert_eq!(Choice { bounce: false }.words(true), "off");
        assert_eq!(Choice { bounce: true }.words(false), "bounce light on");
        assert_eq!(Choice { bounce: true }.words(true), "bounce light on, held back under Physical lighting");
    }

    #[test]
    fn an_aid_that_is_set_wins() {
        assert!(aid_or(Some("1".into()), "1", false));
        assert!(!aid_or(Some("0".into()), "1", true), "an aid set to anything else is off");
        assert!(aid_or(None, "1", true) && !aid_or(None, "1", false), "no aid: the row");
    }

    #[test]
    fn a_refusal_greys_with_its_reason() {
        assert_eq!(status_of(Answer::Unknown), None, "not known: live");
        assert_eq!(status_of(Answer::Admitted), None);
        assert_eq!(status_of(Answer::of_result(&Err::<(), _>("no"), false)), Some("No ray tracing on this GPU"));
        assert_eq!(status_of(Answer::of_result(&Err::<(), _>("no"), true)), Some("Not supported on this GPU"));
        assert_eq!(Answer::of_result(&Ok::<(), ()>(()), false), Answer::Admitted);
        for a in [Answer::Unknown, Answer::Admitted, Answer::NoRayTracing, Answer::Short] {
            assert_eq!(Answer::of(a as u8), a);
        }
    }

    /// Tests that set the run's device answer ([`heard`], kept for the process) or read the row it
    /// greys, one at a time.
    static ANSWERS_HELD: std::sync::Mutex<()> = std::sync::Mutex::new(());

    /// A refused row greys only while it is off; while on it stays live with the reason in its
    /// note, so it can be turned off and then not on again.
    #[test]
    fn a_refused_row_can_always_be_turned_off() {
        for a in [Answer::NoRayTracing, Answer::Short] {
            assert_eq!(refused_status(a, false), status_of(a), "{a:?}: off, greyed with the reason");
            assert_eq!(refused_status(a, true), None, "{a:?}: on, live");
            let note = refused_note(a, true).expect("a note while on");
            assert!(note.starts_with(status_of(a).unwrap()) && note.len() <= nvf_play::settings::NOTE_BUDGET, "{note}");
            assert_eq!(refused_note(a, false), None, "{a:?}: off, the row's own note");
        }
        for a in [Answer::Unknown, Answer::Admitted] {
            for on in [false, true] {
                assert_eq!((refused_status(a, on), refused_note(a, on)), (None, None), "{a:?} on {on}");
            }
        }
        assert_eq!(refused_note(Answer::NoRayTracing, true).as_deref(), Some("No ray tracing on this GPU, so this does nothing. It can be turned off, not on again."));

        // The page on a GPU without ray queries, the row stored on.
        let _held = ANSWERS_HELD.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = App::new();
        let mut g = Graphics::preset(Preset::Vanilla);
        g.rt_bounce_light = true;
        app.insert_resource(g);
        add_rows(&mut app, "Graphics");
        heard(Answer::NoRayTracing);
        let world = app.world_mut();
        let row = |w: &World, key: &str| w.resource::<nvf_play::settings::Settings>().index(key).expect(key);
        let status = |w: &World, key: &str| w.resource::<nvf_play::settings::Settings>().disabled_status(w, row(w, key));
        let note = |w: &World, key: &str| w.resource::<nvf_play::settings::Settings>().note_now(w, row(w, key));
        assert_eq!(status(world, BOUNCE_KEY), None, "on, so live");
        assert!(note(world, BOUNCE_KEY).is_some_and(|n| n.starts_with("No ray tracing on this GPU")), "the reason in the note");
        // Turned off, then greyed: it cannot be turned on again on this GPU.
        let i = row(world, BOUNCE_KEY);
        assert_eq!(nvf_play::settings::flip(world, i), Some(false), "turned off");
        assert_eq!(status(world, BOUNCE_KEY), Some("No ray tracing on this GPU"), "off, greyed");
        assert_eq!(note(world, BOUNCE_KEY), None, "its own note");
        assert_eq!(nvf_play::settings::flip(world, i), None, "not on again");
        heard(Answer::Unknown);
    }

    #[test]
    fn the_rows_register_with_their_notes_and_choices() {
        let _held = ANSWERS_HELD.lock().unwrap_or_else(|e| e.into_inner());
        let mut app = App::new();
        app.insert_resource(Graphics::preset(Preset::Vanilla));
        add_rows(&mut app, "Graphics");
        // The Physical lighting row the shared rules name (settings.rs registers it in the game).
        add_setting(
            &mut app,
            Setting {
                key: "physical-pbr",
                group: "Graphics",
                label: "Physical lighting",
                note: "",
                switches: SWITCHES,
                get: |w| w.resource::<Graphics>().physical_pbr,
                set: |w, on| w.resource_mut::<Graphics>().physical_pbr = on,
                slider: None,
            },
        );
        let s = app.world().resource::<nvf_play::settings::Settings>();
        let i = s.index(BOUNCE_KEY).expect(BOUNCE_KEY);
        let row = s.list()[i];
        assert_eq!((row.label, row.note, row.switches), ("Ray-traced bounce light", BOUNCE_NOTE, SWITCHES));
        assert!(row.note.chars().count() <= 200 && row.note.len() <= nvf_play::settings::NOTE_BUDGET, "{} characters", row.note.len());
        assert!(!row.note.contains("--"), "no switch in the note");
        assert!(row.note.ends_with("Takes effect at the next start."), "read at the start, as the note says");
        assert!(s.applies_at_start(BOUNCE_KEY), "marked as read at the start");
        assert!(s.choices(i).is_none(), "a switch");
        // What the note says holds in both lightings: the entry is not made under Physical
        // lighting, which the note says.
        assert!(BOUNCE_NOTE.contains("Not with Physical lighting yet"));
        // The greying rule (nvf_settings_layout NEEDS_CHOICE) as the page reads it, with no device
        // answer in this run.
        heard(Answer::Unknown);
        let status = |app: &App, key: &str| {
            let s = app.world().resource::<nvf_play::settings::Settings>();
            s.disabled_status(app.world(), s.index(key).unwrap())
        };
        let physical = Some("Not with Physical lighting yet.");
        // Off or on (a vanilla start, then the row on): live.
        assert_eq!(status(&app, BOUNCE_KEY), None);
        app.world_mut().resource_mut::<Graphics>().rt_bounce_light = true;
        assert_eq!(status(&app, BOUNCE_KEY), None);
        // Physical lighting on as well: greyed (the entry is not made there), on or off.
        app.world_mut().resource_mut::<Graphics>().physical_pbr = true;
        assert_eq!(status(&app, BOUNCE_KEY), physical);
        app.world_mut().resource_mut::<Graphics>().rt_bounce_light = false;
        assert_eq!(status(&app, BOUNCE_KEY), physical);
    }
}
