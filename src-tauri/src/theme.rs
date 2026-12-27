//! Light, dark or high contrast: what the user chose, what Windows says, and what follows from
//! both. Nothing of this is saved.

use serde::Serialize;
use tokusa_lib::settings_file::{Settings, Theme};

use crate::models::TaskbarMetrics;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum Look {
    Light,
    Dark,
    HighContrast,
}

/// What is behind the text of the bar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum BarSurface {
    /// The taskbar itself, which is known to fit.
    Transparent,
    Opaque,
    HighContrast,
}

/// Red, green and blue.
pub type Color = [u8; 3];

/// The colors of a high contrast theme, as the user has set them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SystemColors {
    pub ground: Color,
    pub text: Color,
    pub accent: Color,
}

/// One reading. A mode is None if Windows did not say it this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Reading {
    pub high_contrast: bool,
    pub colors: SystemColors,
    pub taskbar_light: Option<bool>,
    pub apps_light: Option<bool>,
    /// Pixels on each side of an icon in the taskbar, on the monitor where it is.
    pub tray_size: u32,
}

/// The latest reading and, for each mode by itself, the last one that was known. Dark until then.
pub struct SystemLook {
    now: Reading,
    taskbar_light: bool,
    apps_light: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Looks {
    pub tray_theme: Look,
    pub bar_theme: Look,
    pub popup_theme: Look,
    pub bar_surface: BarSurface,
}

/// The taskbar as the windows get to know it.
#[derive(Debug, Clone, Serialize)]
pub struct TaskbarView {
    #[serde(flatten)]
    pub metrics: TaskbarMetrics,
    #[serde(flatten)]
    pub looks: Looks,
}

/// The mode of the taskbar: the last one that was known, and whether it was read this time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarMode {
    pub light: bool,
    pub read: bool,
}

pub fn resolve_theme(
    theme: Theme,
    transparent_mini_bar: bool,
    high_contrast: bool,
    system_light: TaskbarMode,
    apps_light: bool,
) -> Looks {
    if high_contrast {
        return Looks {
            tray_theme: Look::HighContrast,
            bar_theme: Look::HighContrast,
            popup_theme: Look::HighContrast,
            bar_surface: BarSurface::HighContrast,
        };
    }
    let of = |light| if light { Look::Light } else { Look::Dark };
    let taskbar = of(system_light.light);
    let (tray_theme, popup_theme) = match theme {
        Theme::Light => (Look::Light, Look::Light),
        Theme::Dark => (Look::Dark, Look::Dark),
        Theme::System => (taskbar, of(apps_light)),
    };
    // An older mode may choose the colors, but it does not prove what the taskbar looks like.
    let bar_theme = if transparent_mini_bar && system_light.read {
        taskbar
    } else {
        tray_theme
    };
    let bar_surface = if system_light.read && bar_theme == taskbar {
        BarSurface::Transparent
    } else {
        BarSurface::Opaque
    };
    Looks {
        tray_theme,
        bar_theme,
        popup_theme,
        bar_surface,
    }
}

impl SystemLook {
    pub fn new(now: Reading) -> Self {
        Self {
            now,
            taskbar_light: now.taskbar_light.unwrap_or(false),
            apps_light: now.apps_light.unwrap_or(false),
        }
    }

    /// True if anything is different from the last time.
    pub fn update(&mut self, now: Reading) -> bool {
        let changed = self.now != now;
        self.now = now;
        self.taskbar_light = now.taskbar_light.unwrap_or(self.taskbar_light);
        self.apps_light = now.apps_light.unwrap_or(self.apps_light);
        changed
    }

    pub fn now(&self) -> &Reading {
        &self.now
    }

    pub fn looks(&self, settings: &Settings) -> Looks {
        let taskbar = TaskbarMode {
            light: self.taskbar_light,
            read: self.now.taskbar_light.is_some(),
        };
        resolve_theme(
            settings.theme,
            settings.transparent_mini_bar,
            self.now.high_contrast,
            taskbar,
            self.apps_light,
        )
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    /// A dark taskbar, for tests about something else.
    pub fn view() -> TaskbarView {
        TaskbarView {
            metrics: TaskbarMetrics::default(),
            looks: SystemLook::new(reading(Some(false), Some(false))).looks(&Settings::default()),
        }
    }

    const THEMES: [Theme; 3] = [Theme::Light, Theme::Dark, Theme::System];

    fn chosen(theme: Theme, transparent_mini_bar: bool) -> Settings {
        Settings {
            theme,
            transparent_mini_bar,
            ..Settings::default()
        }
    }

    fn reading(taskbar_light: Option<bool>, apps_light: Option<bool>) -> Reading {
        Reading {
            high_contrast: false,
            colors: SystemColors {
                ground: [0; 3],
                text: [255; 3],
                accent: [0, 255, 255],
            },
            taskbar_light,
            apps_light,
            tray_size: 16,
        }
    }

    fn mode(light: bool) -> Look {
        if light {
            Look::Light
        } else {
            Look::Dark
        }
    }

    #[test]
    fn every_choice_with_every_mode_of_windows() {
        for theme in THEMES {
            for (taskbar, apps) in [(true, true), (true, false), (false, true), (false, false)] {
                let plain = reading(Some(taskbar), Some(apps));
                let mut look = SystemLook::new(plain);
                let (bar, popup) = match theme {
                    Theme::Light => (Look::Light, Look::Light),
                    Theme::Dark => (Look::Dark, Look::Dark),
                    Theme::System => (mode(taskbar), mode(apps)),
                };
                let expected = Looks {
                    tray_theme: bar,
                    bar_theme: bar,
                    popup_theme: popup,
                    bar_surface: if bar == mode(taskbar) {
                        BarSurface::Transparent
                    } else {
                        BarSurface::Opaque
                    },
                };
                assert_eq!(
                    look.looks(&chosen(theme, false)),
                    expected,
                    "{theme:?} {taskbar} {apps}"
                );

                let contrast = Reading {
                    high_contrast: true,
                    ..plain
                };
                assert!(look.update(contrast));
                let all = Looks {
                    tray_theme: Look::HighContrast,
                    bar_theme: Look::HighContrast,
                    popup_theme: Look::HighContrast,
                    bar_surface: BarSurface::HighContrast,
                };
                assert_eq!(look.looks(&chosen(theme, false)), all);
                assert!(look.update(plain));
                assert_eq!(
                    look.looks(&chosen(theme, false)),
                    expected,
                    "back to the choice"
                );
                assert!(!look.update(plain), "nothing new");
            }
        }
    }

    #[test]
    fn a_mode_that_cannot_be_read_stays_as_it_was_but_proves_nothing() {
        use BarSurface::{Opaque, Transparent};
        let mut look = SystemLook::new(reading(None, None));
        let seen = |look: &SystemLook, theme| {
            let looks = look.looks(&chosen(theme, false));
            assert_eq!(looks.bar_theme, looks.tray_theme);
            (looks.bar_theme, looks.popup_theme, looks.bar_surface)
        };
        let dark = (Look::Dark, Look::Dark, Opaque);
        assert_eq!(seen(&look, Theme::System), dark, "never read");

        look.update(reading(Some(true), Some(true)));
        let light = (Look::Light, Look::Light, Transparent);
        assert_eq!(seen(&look, Theme::System), light);
        assert!(look.update(reading(None, Some(true))));
        let unsure = (Look::Light, Look::Light, Opaque);
        assert_eq!(seen(&look, Theme::System), unsure, "the last one, not dark");
        assert_eq!(seen(&look, Theme::Light), unsure, "also if it seems to fit");

        // Each one by itself, and neither stands in for the other.
        look.update(reading(Some(false), None));
        let mixed = (Look::Dark, Look::Light, Transparent);
        assert_eq!(seen(&look, Theme::System), mixed);
        look.update(reading(None, None));
        let both = (Look::Dark, Look::Light, Opaque);
        assert_eq!(seen(&look, Theme::System), both);
        look.update(reading(Some(true), Some(true)));
        assert_eq!(seen(&look, Theme::System), light, "read again");
    }

    /// The table of the specification: nine rows, each with the option off and on, and each of
    /// these without and with high contrast.
    #[test]
    fn a_transparent_bar_goes_with_the_taskbar_and_nothing_else_does() {
        use BarSurface::{Opaque, Transparent};
        use Look::{Dark, HighContrast, Light};
        let mut seen = 0;
        // Of the taskbar before it could not be read any more, and of the apps.
        for (before, apps) in [(true, true), (true, false), (false, true), (false, false)] {
            let (before_look, apps_look) = (mode(before), mode(apps));
            let system = Theme::System;
            #[rustfmt::skip]
            let rows = [
                // chosen, taskbar now,      bar if off,             bar if on,              tray, popup
                (system, Some(true), (Light, Transparent), (Light, Transparent), Light, apps_look),
                (system, Some(false), (Dark, Transparent), (Dark, Transparent), Dark, apps_look),
                (system, None, (before_look, Opaque), (before_look, Opaque), before_look, apps_look),
                (Theme::Light, Some(true), (Light, Transparent), (Light, Transparent), Light, Light),
                (Theme::Light, Some(false), (Light, Opaque), (Dark, Transparent), Light, Light),
                (Theme::Light, None, (Light, Opaque), (Light, Opaque), Light, Light),
                (Theme::Dark, Some(true), (Dark, Opaque), (Light, Transparent), Dark, Dark),
                (Theme::Dark, Some(false), (Dark, Transparent), (Dark, Transparent), Dark, Dark),
                (Theme::Dark, None, (Dark, Opaque), (Dark, Opaque), Dark, Dark),
            ];
            for (theme, now, off, on, tray_theme, popup_theme) in rows {
                for (transparent, (bar_theme, bar_surface)) in [(false, off), (true, on)] {
                    let what = format!("{theme:?} {now:?} {transparent} {before} {apps}");
                    let settings = chosen(theme, transparent);
                    let mut look = SystemLook::new(reading(Some(before), Some(apps)));
                    let plain = reading(now, Some(apps));
                    look.update(plain);
                    let expected = Looks {
                        tray_theme,
                        bar_theme,
                        popup_theme,
                        bar_surface,
                    };
                    assert_eq!(look.looks(&settings), expected, "{what}");
                    // The bar has nothing to do with the mode of the apps.
                    look.update(reading(now, None));
                    assert_eq!(look.looks(&settings), expected, "{what}, apps unknown");

                    look.update(Reading {
                        high_contrast: true,
                        ..plain
                    });
                    let all = Looks {
                        tray_theme: HighContrast,
                        bar_theme: HighContrast,
                        popup_theme: HighContrast,
                        bar_surface: BarSurface::HighContrast,
                    };
                    assert_eq!(look.looks(&settings), all, "{what}, high contrast");
                    // Whatever was chosen meanwhile counts as soon as it is over.
                    look.update(reading(Some(true), Some(apps)));
                    let after = look.looks(&chosen(Theme::Dark, transparent));
                    let bar = if transparent {
                        (Light, Transparent)
                    } else {
                        (Dark, Opaque)
                    };
                    assert_eq!(
                        (after.bar_theme, after.bar_surface),
                        bar,
                        "{what}, after it"
                    );
                    seen += 2;
                }
            }
        }
        assert_eq!(seen, 4 * 36);
    }

    #[test]
    fn a_transparent_bar_gets_its_ground_back_while_the_taskbar_is_unknown() {
        use BarSurface::{Opaque, Transparent};
        use Look::{Dark, Light};
        let bar = |look: &SystemLook, theme, transparent| {
            let looks = look.looks(&chosen(theme, transparent));
            (looks.bar_theme, looks.bar_surface)
        };
        let never = SystemLook::new(reading(None, Some(true)));
        for transparent in [false, true] {
            let all = THEMES.map(|theme| bar(&never, theme, transparent));
            assert_eq!(all, [(Light, Opaque), (Dark, Opaque), (Dark, Opaque)]);
        }
        // Fits, does not fit, unknown, the same again, unknown, the other one.
        let steps = [Some(false), Some(true), None, Some(true), None, Some(false)];
        let on = [
            (Dark, Transparent),
            (Light, Transparent),
            (Dark, Opaque),
            (Light, Transparent),
            (Dark, Opaque),
            (Dark, Transparent),
        ];
        let off = [
            (Dark, Transparent),
            (Dark, Opaque),
            (Dark, Opaque),
            (Dark, Opaque),
            (Dark, Opaque),
            (Dark, Transparent),
        ];
        let mut look = never;
        for (step, (on, off)) in steps.into_iter().zip(on.into_iter().zip(off)) {
            assert!(look.update(reading(step, Some(true))), "drawn again");
            assert_eq!(bar(&look, Theme::Dark, true), on, "{step:?}");
            assert_eq!(bar(&look, Theme::Dark, false), off, "{step:?}");
        }
        // With the choice of Windows, only the ground goes and comes.
        look.update(reading(Some(true), Some(true)));
        look.update(reading(None, Some(true)));
        assert_eq!(bar(&look, Theme::System, true), (Light, Opaque));
        assert!(look.update(reading(Some(true), Some(true))));
        assert_eq!(bar(&look, Theme::System, true), (Light, Transparent));
    }

    #[test]
    fn the_windows_get_fixed_words() {
        let view = TaskbarView {
            metrics: TaskbarMetrics::default(),
            looks: SystemLook::new(reading(Some(true), Some(false))).looks(&Settings::default()),
        };
        let json = serde_json::to_value(view).unwrap();
        let words = [
            ("trayTheme", "light"),
            ("barTheme", "light"),
            ("popupTheme", "dark"),
            ("barSurface", "transparent"),
            ("sizeMode", "default"),
        ];
        for (key, word) in words {
            assert_eq!(json[key], word, "{key}");
        }
        assert_eq!(
            serde_json::to_value(Look::HighContrast).unwrap(),
            "highContrast"
        );
    }
}
