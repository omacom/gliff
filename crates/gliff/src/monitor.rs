//! The header's screen buttons: use the selected machine as one more screen
//! of this one ([`display`](crate::display)), placed where the user said it
//! stands, and stop it again.

use std::cell::{Cell, RefCell};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk4::{self as gtk, glib};
use libadwaita as adw;
use serde::{Deserialize, Serialize};

use crate::display::{Display, Target};
use crate::{App, Config};

/// Where a machine's screen stands next to this computer's, per machine in
/// the config.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    /// `left`, `right`, `above` or `below` this computer's screens.
    pub side: String,
    /// `start`, `center` or `end`: which edges line up along that side.
    pub alignment: String,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            side: "right".into(),
            alignment: "start".into(),
        }
    }
}

const SIDES: [(&str, &str, i32, i32); 4] = [
    ("above", "Above", 1, 0),
    ("left", "Left", 0, 1),
    ("right", "Right", 2, 1),
    ("below", "Below", 1, 2),
];
const ALIGNMENTS: [(&str, &str); 3] = [
    ("start", "Align top or left edges"),
    ("center", "Center"),
    ("end", "Align bottom or right edges"),
];

impl Settings {
    fn valid(&self) -> bool {
        SIDES.iter().any(|(s, ..)| *s == self.side)
            && ALIGNMENTS.iter().any(|(a, _)| *a == self.alignment)
    }
}

type Running = Rc<RefCell<Option<Display>>>;

/// Single-slot tracker for the active screen-lending attempt, keyed by a
/// monotonically increasing generation so a stale completion callback cannot
/// clear a newer session for the same machine.
struct ActiveSlot<T> {
    next_generation: Cell<u64>,
    current: RefCell<Option<(u64, String, T)>>,
}

impl<T> ActiveSlot<T> {
    fn new() -> Self {
        Self {
            next_generation: Cell::new(0),
            current: RefCell::new(None),
        }
    }

    fn is_busy(&self) -> bool {
        self.current.borrow().is_some()
    }

    fn name(&self) -> Option<String> {
        self.current.borrow().as_ref().map(|(_, n, _)| n.clone())
    }

    fn owns(&self, name: &str) -> bool {
        self.current
            .borrow()
            .as_ref()
            .is_some_and(|(_, n, _)| n == name)
    }

    fn next_generation(&self) -> u64 {
        let generation = self.next_generation.get().wrapping_add(1);
        self.next_generation.set(generation);
        generation
    }

    fn set(&self, generation: u64, name: String, value: T) -> bool {
        let mut current = self.current.borrow_mut();
        if current.is_some() {
            return false;
        }
        *current = Some((generation, name, value));
        true
    }

    fn clear_if(&self, generation: u64) -> bool {
        let mut current = self.current.borrow_mut();
        if current.as_ref().is_some_and(|(g, ..)| *g == generation) {
            current.take();
            true
        } else {
            false
        }
    }
}

impl<T: Clone> ActiveSlot<T> {
    fn value(&self) -> Option<T> {
        self.current.borrow().as_ref().map(|(_, _, v)| v.clone())
    }
}

enum Selection {
    Ssh(String),
    NotSsh,
    None,
}

pub struct Controller {
    ui: Weak<App>,
    button: gtk::Button,
    settings_button: gtk::Button,
    /// The machine whose screen is starting or in use, and its display.
    running: ActiveSlot<Running>,
    /// The machine whose screen was used last. Its tab stays the selected
    /// one while no other machine is shown, so the button and the settings
    /// still apply to it after the screen stops.
    chosen: RefCell<Option<String>>,
}

impl Controller {
    pub fn install(ui: &Rc<App>, button: &gtk::Button, settings: &gtk::Button) -> Rc<Self> {
        let this = Rc::new(Self {
            ui: Rc::downgrade(ui),
            button: button.clone(),
            settings_button: settings.clone(),
            running: ActiveSlot::new(),
            chosen: RefCell::new(None),
        });
        let c = this.clone();
        button.connect_clicked(move |_| {
            if c.running.is_busy() {
                c.stop();
                return;
            }
            let name = match c.selected() {
                Selection::Ssh(name) => name,
                Selection::NotSsh => {
                    c.note("Only a machine reached over SSH can be used as a screen.");
                    return;
                }
                Selection::None => {
                    c.note("Select a machine's tab first.");
                    return;
                }
            };
            let saved = c.saved(&name);
            match saved.filter(Settings::valid) {
                Some(settings) => c.start(name, &settings),
                None => c.configure(name, true),
            }
        });
        let c = this.clone();
        settings.connect_clicked(move |_| match c.selected() {
            Selection::Ssh(name) => c.configure(name, false),
            Selection::NotSsh => {
                c.note("Only a machine reached over SSH can be used as a screen.");
            }
            Selection::None => c.note("Select a machine's tab first."),
        });
        // The screen would outlive the window with nothing left to stop it:
        // give it back when the window closes. The server removes its output
        // once ssh is gone, even after this process exits.
        let weak = Rc::downgrade(&this);
        ui.window.connect_close_request(move |_| {
            if let Some(c) = weak.upgrade() {
                c.stop();
            }
            glib::Propagation::Proceed
        });
        this.refresh();
        this
    }

    /// The machine of the selected tab, distinguishing non-SSH tabs from no
    /// selection so the user gets an accurate message.
    fn selected(&self) -> Selection {
        let Some(ui) = self.ui.upgrade() else {
            return Selection::None;
        };
        let active = ui.active.borrow();
        match active.as_ref() {
            Some(s) if matches!(s.endpoint, crate::Endpoint::Ssh(_)) => {
                Selection::Ssh(s.name.clone())
            }
            Some(_) => Selection::NotSsh,
            None => match self.chosen() {
                Some(name) => Selection::Ssh(name),
                None => Selection::None,
            },
        }
    }

    /// The machine whose tab is selected without its session shown.
    pub fn chosen(&self) -> Option<String> {
        self.chosen.borrow().clone()
    }

    /// The machine whose screen is currently starting or in use.
    pub fn running_name(&self) -> Option<String> {
        self.running.name()
    }

    /// `name`'s tab is selected without its session shown.
    pub fn choose(&self, name: &str) {
        *self.chosen.borrow_mut() = Some(name.to_owned());
    }

    /// Another machine is shown: its tab is the selected one now.
    pub fn unchoose(&self) {
        self.chosen.borrow_mut().take();
    }

    /// Drop `name` as the selected tab when the user forgets it.
    pub fn forget(&self, name: &str) {
        let mut chosen = self.chosen.borrow_mut();
        if chosen.as_deref() == Some(name) {
            chosen.take();
        }
    }

    fn saved(&self, name: &str) -> Option<Settings> {
        let ui = self.ui.upgrade()?;
        Config::load(&ui.config_path).monitors.get(name).cloned()
    }

    /// Whether `name`'s screen is starting or in use.
    pub fn owns(&self, name: &str) -> bool {
        self.running.owns(name)
    }

    fn note(&self, message: &str) {
        if let Some(ui) = self.ui.upgrade() {
            // Do not plaster a persistent centered status label over another
            // machine's live stream; show a transient hint pill instead.
            if crate::active(&ui).is_some() {
                crate::show_hint(&ui, message);
            } else {
                crate::show_status(&ui, message);
            }
        }
    }

    fn refresh(&self) {
        let running = self.running.is_busy();
        self.button.set_icon_name(if running {
            crate::STOP_ICON
        } else {
            "video-display-symbolic"
        });
        self.button.set_tooltip_text(Some(if running {
            "Stop using the other machine's screen"
        } else {
            "Use the selected machine's screen as one more screen"
        }));
        self.settings_button.set_sensitive(!running);
        if let Some(ui) = self.ui.upgrade() {
            crate::refresh_tabs(&ui);
        }
    }

    /// Ask where `name`'s screen stands; with `connect`, use it right away.
    fn configure(self: &Rc<Self>, name: String, connect: bool) {
        if self.running.is_busy() {
            return;
        }
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        let saved = self
            .saved(&name)
            .filter(Settings::valid)
            .unwrap_or_default();
        let dialog = adw::AlertDialog::new(
            Some("Use as a screen"),
            Some(&format!(
                "Where is {name}'s screen relative to this computer's? Your apps keep \
                 running here; {name} shows them and its keyboard and mouse control them."
            )),
        );
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        let grid = gtk::Grid::builder()
            .row_spacing(6)
            .column_spacing(6)
            .halign(gtk::Align::Center)
            .build();
        grid.attach(&gtk::Label::new(Some("This computer")), 1, 1, 1, 1);
        let mut sides: Vec<(&'static str, gtk::ToggleButton)> = Vec::new();
        for (side, label, x, y) in SIDES {
            let b = gtk::ToggleButton::with_label(label);
            if let Some((_, first)) = sides.first() {
                b.set_group(Some(first));
            }
            b.set_active(saved.side == side);
            grid.attach(&b, x, y, 1, 1);
            sides.push((side, b));
        }
        content.append(&grid);
        let labels: Vec<&str> = ALIGNMENTS.iter().map(|(_, l)| *l).collect();
        let align = gtk::DropDown::from_strings(&labels);
        align.set_selected(
            ALIGNMENTS
                .iter()
                .position(|(a, _)| *a == saved.alignment)
                .unwrap_or(0) as u32,
        );
        content.append(&align);
        dialog.set_extra_child(Some(&content));
        dialog.add_responses(&[
            ("cancel", "Cancel"),
            ("save", if connect { "Save and Use" } else { "Save" }),
        ]);
        dialog.set_response_appearance("save", adw::ResponseAppearance::Suggested);
        dialog.set_default_response(Some("save"));
        dialog.set_close_response("cancel");
        let c = self.clone();
        glib::spawn_future_local(async move {
            if dialog.choose_future(Some(&ui.window)).await != "save" {
                return;
            }
            let settings = Settings {
                side: sides
                    .iter()
                    .find(|(_, b)| b.is_active())
                    .map_or("right", |(s, _)| *s)
                    .into(),
                alignment: ALIGNMENTS[(align.selected() as usize).min(2)].0.into(),
            };
            let mut config = Config::load(&ui.config_path);
            config.monitors.insert(name.clone(), settings.clone());
            if let Err(e) = config.save(&ui.config_path) {
                c.note(&format!("Cannot save the screen settings: {e}"));
                return;
            }
            if connect {
                c.start(name, &settings);
            }
        });
    }

    fn start(self: &Rc<Self>, name: String, settings: &Settings) {
        let Some(ui) = self.ui.upgrade() else {
            return;
        };
        if self.running.is_busy() {
            return;
        }
        // Showing that machine here while it shows this screen would put
        // the screen inside itself. Its tab stays selected, not the next one.
        crate::show_lending(&ui, &name);
        let target = Target {
            host: name.clone(),
            remote_bin: ui.cli.remote_gliff.clone(),
        };
        let generation = self.running.next_generation();
        let weak = Rc::downgrade(self);
        let ended_name = name.clone();
        let display = Display::start(&target, &settings.side, &settings.alignment, move |why| {
            let Some(c) = weak.upgrade() else {
                return;
            };
            if !c.running.clear_if(generation) {
                return;
            }
            c.note(&match why {
                Some(why) => format!("{ended_name}'s screen stopped: {why}"),
                None => format!("Stopped using {ended_name}'s screen."),
            });
            c.refresh();
        });
        let set = self.running.set(generation, name.clone(), display);
        debug_assert!(set);
        self.note(&format!("Using {name}'s screen. Stop gives it back."));
        self.refresh();
    }

    pub fn stop(&self) {
        if let Some(display) = self.running.value() {
            if let Some(d) = display.borrow_mut().as_mut() {
                d.stop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn active_slot_rejects_overlap_and_stale_generation_clears() {
        let slot = ActiveSlot::new();
        assert!(!slot.is_busy());

        let g1 = slot.next_generation();
        assert!(slot.set(g1, "alice".into(), 1));
        assert!(slot.is_busy());
        assert!(slot.owns("alice"));
        assert_eq!(slot.name().as_deref(), Some("alice"));

        // A second start while busy is rejected.
        let g2 = slot.next_generation();
        assert!(!slot.set(g2, "bob".into(), 2));
        assert!(slot.owns("alice"));

        // Clearing with the right generation frees the slot, then a new
        // attempt for the same machine gets a distinct generation.
        assert!(slot.clear_if(g1));
        assert!(!slot.is_busy());

        let g3 = slot.next_generation();
        assert!(slot.set(g3, "alice".into(), 3));
        // A stale completion from g1 cannot clear g3 even for the same name.
        assert!(!slot.clear_if(g1));
        assert!(slot.owns("alice"));
        assert_eq!(slot.value(), Some(3));
        assert!(slot.clear_if(g3));
        assert!(!slot.is_busy());
    }
}
