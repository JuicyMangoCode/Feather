// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Hotkeys: a key or a mouse button, with any of Ctrl, Alt, Shift and Win held.
//!
//! Feather listens for them without taking them: the game still gets every key press,
//! so F8 can save a clip and still open a game's console. That changes how keys match.
//! Two bindings can share a key with different modifiers (F8 and Shift+F8), and a key
//! pressed with extra modifiers held still counts (F8 while holding Shift to sprint). The
//! most specific binding whose modifiers are all held wins.
//!
//! Written in settings and the config as `Ctrl+Shift+F8`, `Mouse 4` or `Alt+Middle
//! Click`, case-insensitively; [`Hotkey`]'s `Display` gives the canonical spelling.

use std::fmt;
use std::str::FromStr;
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Modifiers(u8);

impl Modifiers {
    pub const NONE: Self = Self(0);
    pub const CTRL: Self = Self(1);
    pub const ALT: Self = Self(2);
    pub const SHIFT: Self = Self(4);
    pub const WIN: Self = Self(8);
    const ALL: [(Self, &'static str); 4] = [
        (Self::CTRL, "Ctrl"),
        (Self::ALT, "Alt"),
        (Self::SHIFT, "Shift"),
        (Self::WIN, "Win"),
    ];

    #[must_use]
    pub const fn with(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[must_use]
    pub const fn without(self, other: Self) -> Self {
        Self(self.0 & !other.0)
    }

    #[must_use]
    pub const fn and(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        self.0 & other.0 == other.0
    }

    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    #[must_use]
    pub const fn count(self) -> u32 {
        self.0.count_ones()
    }

    #[must_use]
    pub const fn of_key(virtual_key: u8) -> Option<Self> {
        match virtual_key {
            0x10 | 0xA0 | 0xA1 => Some(Self::SHIFT),
            0x11 | 0xA2 | 0xA3 => Some(Self::CTRL),
            0x12 | 0xA4 | 0xA5 => Some(Self::ALT),
            0x5B | 0x5C => Some(Self::WIN),
            _ => None,
        }
    }

    /// Their names in the usual order, for showing while a key is being picked.
    #[must_use]
    pub fn names(self) -> Vec<&'static str> {
        Self::ALL
            .iter()
            .filter(|(modifier, _)| self.contains(*modifier))
            .map(|&(_, name)| name)
            .collect()
    }

    fn parse(word: &str) -> Option<Self> {
        match word.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => Some(Self::CTRL),
            "alt" => Some(Self::ALT),
            "shift" => Some(Self::SHIFT),
            "win" | "windows" | "meta" | "super" => Some(Self::WIN),
            _ => None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Trigger {
    Key(u8),
    Mouse(MouseButton),
}

const ESCAPE: u8 = 0x1B;
const BACKSPACE: u8 = 0x08;
const DELETE: u8 = 0x2E;

/// Keys by name, with their Windows virtual-key codes. Letters, digits and F1 to F24 are
/// worked out instead (see [`key_name`]). Punctuation is named as on a US layout.
const NAMED_KEYS: &[(u8, &str)] = &[
    (0x08, "Backspace"),
    (0x09, "Tab"),
    (0x0D, "Enter"),
    (0x13, "Pause"),
    (0x14, "Caps Lock"),
    (ESCAPE, "Esc"),
    (0x20, "Space"),
    (0x21, "Page Up"),
    (0x22, "Page Down"),
    (0x23, "End"),
    (0x24, "Home"),
    (0x25, "Left"),
    (0x26, "Up"),
    (0x27, "Right"),
    (0x28, "Down"),
    (0x2C, "Print Screen"),
    (0x2D, "Insert"),
    (DELETE, "Delete"),
    (0x5D, "Menu"),
    (0x6A, "Num *"),
    (0x6B, "Num +"),
    (0x6D, "Num -"),
    (0x6E, "Num ."),
    (0x6F, "Num /"),
    (0x90, "Num Lock"),
    (0x91, "Scroll Lock"),
    (0xAD, "Mute"),
    (0xAE, "Volume Down"),
    (0xAF, "Volume Up"),
    (0xB0, "Next Track"),
    (0xB1, "Previous Track"),
    (0xB3, "Play Pause"),
    (0xBA, ";"),
    (0xBB, "="),
    (0xBC, ","),
    (0xBD, "-"),
    (0xBE, "."),
    (0xBF, "/"),
    (0xC0, "`"),
    (0xDB, "["),
    (0xDC, "\\"),
    (0xDD, "]"),
    (0xDE, "'"),
];

const MOUSE_NAMES: &[(MouseButton, &str)] = &[
    (MouseButton::Left, "Left Click"),
    (MouseButton::Right, "Right Click"),
    (MouseButton::Middle, "Middle Click"),
    (MouseButton::Back, "Mouse 4"),
    (MouseButton::Forward, "Mouse 5"),
];

/// The name of the key with virtual-key code `virtual_key`, if it can be a hotkey.
#[must_use]
pub fn key_name(virtual_key: u8) -> Option<String> {
    match virtual_key {
        b'0'..=b'9' | b'A'..=b'Z' => Some(char::from(virtual_key).to_string()),
        0x60..=0x69 => Some(format!("Num {}", virtual_key - 0x60)),
        0x70..=0x87 => Some(format!("F{}", virtual_key - 0x6F)),
        _ => NAMED_KEYS
            .iter()
            .find(|&&(code, _)| code == virtual_key)
            .map(|&(_, name)| name.to_owned()),
    }
}

fn key_by_name(name: &str) -> Option<u8> {
    let upper = name.to_ascii_uppercase();
    if let [single] = upper.as_bytes()
        && single.is_ascii_alphanumeric()
    {
        return Some(*single);
    }
    if let Some(n) = upper.strip_prefix('F').and_then(|n| n.parse::<u8>().ok())
        && (1..=24).contains(&n)
    {
        return Some(0x6F + n);
    }
    if let Some(n) = upper
        .strip_prefix("NUM ")
        .and_then(|n| n.parse::<u8>().ok())
        && n <= 9
    {
        return Some(0x60 + n);
    }
    NAMED_KEYS
        .iter()
        .find(|(_, known)| known.eq_ignore_ascii_case(name))
        .map(|&(code, _)| code)
}

impl Trigger {
    /// Whether this can be a hotkey at all. The main mouse buttons can't: every click in
    /// every game would save a clip. Esc can't either; it cancels picking a key.
    #[must_use]
    pub const fn bindable(self) -> bool {
        !matches!(
            self,
            Self::Mouse(MouseButton::Left | MouseButton::Right) | Self::Key(ESCAPE)
        )
    }
}

impl fmt::Display for Trigger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Key(code) => match key_name(*code) {
                Some(name) => f.write_str(&name),
                None => write!(f, "Key {code}"),
            },
            Self::Mouse(button) => {
                let name = MOUSE_NAMES
                    .iter()
                    .find(|(known, _)| known == button)
                    .map_or("Mouse", |&(_, name)| name);
                f.write_str(name)
            }
        }
    }
}

impl FromStr for Trigger {
    type Err = ();

    fn from_str(name: &str) -> Result<Self, ()> {
        let name = name.trim();
        if let Some(&(button, _)) = MOUSE_NAMES.iter().find(|(_, known)| {
            known.eq_ignore_ascii_case(name) || known.replace(' ', "").eq_ignore_ascii_case(name)
        }) {
            return Ok(Self::Mouse(button));
        }
        if let Some(code) = name
            .strip_prefix("Key ")
            .or_else(|| name.strip_prefix("key "))
            .and_then(|n| n.parse::<u8>().ok())
        {
            return Ok(Self::Key(code));
        }
        key_by_name(name).map(Self::Key).ok_or(())
    }
}

/// A hotkey: a trigger with the modifiers that must be held with it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct Hotkey {
    pub modifiers: Modifiers,
    pub trigger: Trigger,
}

impl Hotkey {
    #[must_use]
    pub const fn key(virtual_key: u8) -> Self {
        Self {
            modifiers: Modifiers::NONE,
            trigger: Trigger::Key(virtual_key),
        }
    }

    #[must_use]
    pub fn parts(&self) -> Vec<String> {
        let mut parts: Vec<String> = self
            .modifiers
            .names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        parts.push(self.trigger.to_string());
        parts
    }
}

impl fmt::Display for Hotkey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.parts().join("+"))
    }
}

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
pub enum HotkeyError {
    #[error("no key given")]
    Empty,
    #[error("{0:?} isn't a key Feather knows")]
    Unknown(String),
    #[error("a hotkey needs one key or button, after any Ctrl, Alt, Shift or Win")]
    NoTrigger,
    #[error("{0} can't be a hotkey")]
    NotBindable(String),
}

impl FromStr for Hotkey {
    type Err = HotkeyError;

    fn from_str(text: &str) -> Result<Self, HotkeyError> {
        let text = text.trim();
        if text.is_empty() {
            return Err(HotkeyError::Empty);
        }
        // "+" alone, or "Ctrl++", means the key itself, which no layout puts on its own key
        // without Shift; "Num +" is the one plus key, so split carefully.
        let mut parts: Vec<&str> = Vec::new();
        let mut rest = text;
        while let Some(index) = rest.find('+') {
            let (before, after) = rest.split_at(index);
            if before.trim().is_empty() || before.trim().eq_ignore_ascii_case("num") {
                break;
            }
            parts.push(before.trim());
            rest = &after[1..];
        }
        parts.push(rest.trim());

        let (last, modifiers) = parts.split_last().ok_or(HotkeyError::Empty)?;
        let mut held = Modifiers::NONE;
        for word in modifiers {
            let modifier =
                Modifiers::parse(word).ok_or_else(|| HotkeyError::Unknown((*word).to_owned()))?;
            held = held.with(modifier);
        }
        if Modifiers::parse(last).is_some() {
            return Err(HotkeyError::NoTrigger);
        }
        let trigger: Trigger = last
            .parse()
            .map_err(|()| HotkeyError::Unknown((*last).to_owned()))?;
        if !trigger.bindable() {
            return Err(HotkeyError::NotBindable(trigger.to_string()));
        }
        Ok(Self {
            modifiers: held,
            trigger,
        })
    }
}

/// Which of `bindings` a press of `trigger` with `held` modifiers fires: of those on
/// that trigger whose modifiers are all held, the one needing the most.
pub fn pick<T>(bindings: &[(Hotkey, T)], trigger: Trigger, held: Modifiers) -> Option<&T> {
    bindings
        .iter()
        .filter(|(hotkey, _)| hotkey.trigger == trigger && held.contains(hotkey.modifiers))
        .max_by_key(|(hotkey, _)| hotkey.modifiers.count())
        .map(|(_, action)| action)
}

/// One change of a key or button, as the input listener sees it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Input {
    KeyDown(u8),
    KeyUp(u8),
    MouseDown(MouseButton),
    MouseUp(MouseButton),
}

/// What is held right now, from the stream of [`Input`]s: tells a fresh press from the
/// repeats Windows sends while a key is held.
#[derive(Clone, Debug, Default)]
pub struct Held {
    modifiers: Modifiers,
    /// Triggers held, with when each was last heard from (its press or a repeat).
    down: Vec<(Trigger, Instant)>,
}

/// How long a held key can go without a repeat. Windows repeats a held key at least twice
/// a second after at most a second, so a key "held" and silent for longer was let go while
/// something else had the keyboard (a UAC prompt, the lock screen), and its next press is
/// a real one.
const SILENT_HOLD: Duration = Duration::from_millis(1500);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    Pressed(Trigger, Modifiers),
    Modifiers(Modifiers),
    Nothing,
}

impl Held {
    #[must_use]
    pub const fn modifiers(&self) -> Modifiers {
        self.modifiers
    }

    pub fn apply(&mut self, input: Input, now: Instant) -> Change {
        let (trigger, down) = match input {
            Input::KeyDown(code) | Input::KeyUp(code) => {
                let down = matches!(input, Input::KeyDown(_));
                if let Some(modifier) = Modifiers::of_key(code) {
                    let before = self.modifiers;
                    self.modifiers = if down {
                        before.with(modifier)
                    } else {
                        before.without(modifier)
                    };
                    return if self.modifiers == before {
                        Change::Nothing
                    } else {
                        Change::Modifiers(self.modifiers)
                    };
                }
                (Trigger::Key(code), down)
            }
            Input::MouseDown(button) => (Trigger::Mouse(button), true),
            Input::MouseUp(button) => (Trigger::Mouse(button), false),
        };
        if !down {
            self.down.retain(|(held, _)| *held != trigger);
            return Change::Nothing;
        }
        let Some((_, heard)) = self.down.iter_mut().find(|(held, _)| *held == trigger) else {
            self.down.push((trigger, now));
            return Change::Pressed(trigger, self.modifiers);
        };
        // Keys repeat while held; mouse buttons never do, so a second press of one
        // always means its release was missed.
        let repeat = matches!(trigger, Trigger::Key(_))
            && now.saturating_duration_since(*heard) <= SILENT_HOLD;
        *heard = now;
        if repeat {
            Change::Nothing
        } else {
            Change::Pressed(trigger, self.modifiers)
        }
    }

    /// Drops modifiers the system says aren't held (a release missed while the lock
    /// screen had the keyboard, say). `actual` is what is really held.
    pub fn correct(&mut self, actual: Modifiers) {
        self.modifiers = self.modifiers.and(actual);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Pick {
    Waiting(Modifiers),
    Picked(Hotkey),
    Cleared,
    Cancelled,
}

/// What a press means while a key is being picked. Presses of the main mouse buttons
/// are ignored (clicking around while picking is normal), as are modifier releases
/// that leave nothing picked.
#[must_use]
pub fn picking(change: Change) -> Option<Pick> {
    match change {
        Change::Modifiers(held) => Some(Pick::Waiting(held)),
        Change::Pressed(Trigger::Key(ESCAPE), _) => Some(Pick::Cancelled),
        Change::Pressed(Trigger::Key(BACKSPACE | DELETE), held) if held.is_empty() => {
            Some(Pick::Cleared)
        }
        Change::Pressed(trigger, held) if trigger.bindable() => Some(Pick::Picked(Hotkey {
            modifiers: held,
            trigger,
        })),
        Change::Pressed(..) | Change::Nothing => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(text: &str) -> Hotkey {
        text.parse().unwrap_or_else(|e| panic!("{text}: {e}"))
    }

    #[test]
    fn spellings_read_and_print_back_the_same() {
        for (written, canonical) in [
            ("F8", "F8"),
            ("f8", "F8"),
            ("ctrl+shift+f8", "Ctrl+Shift+F8"),
            ("Shift + Ctrl + F8", "Ctrl+Shift+F8"),
            ("control+alt+delete", "Ctrl+Alt+Delete"),
            ("mouse 4", "Mouse 4"),
            ("Mouse5", "Mouse 5"),
            ("Alt+Middle Click", "Alt+Middle Click"),
            ("win+g", "Win+G"),
            ("Num +", "Num +"),
            ("Ctrl+Num +", "Ctrl+Num +"),
            ("Num 7", "Num 7"),
            ("F24", "F24"),
            ("`", "`"),
            ("Shift+[", "Shift+["),
            ("Page Down", "Page Down"),
            ("Key 255", "Key 255"),
        ] {
            let hotkey = parse(written);
            assert_eq!(hotkey.to_string(), canonical, "{written}");
            assert_eq!(parse(canonical), hotkey, "{canonical} reads back");
        }
    }

    #[test]
    fn names_cover_what_the_listener_can_report() {
        assert_eq!(parse("F8"), Hotkey::key(0x77));
        assert_eq!(parse("A").trigger, Trigger::Key(b'A'));
        assert_eq!(parse("0").trigger, Trigger::Key(b'0'));
        assert_eq!(parse("Num 0").trigger, Trigger::Key(0x60));
        for code in 0..=255u8 {
            if let Some(name) = key_name(code) {
                let trigger: Trigger = name.parse().unwrap_or_else(|()| panic!("{name}"));
                assert_eq!(trigger, Trigger::Key(code), "{name}");
            }
        }
    }

    #[test]
    fn the_wrong_things_are_refused() {
        assert_eq!("".parse::<Hotkey>(), Err(HotkeyError::Empty));
        assert_eq!("Ctrl".parse::<Hotkey>(), Err(HotkeyError::NoTrigger));
        assert_eq!("Ctrl+Shift".parse::<Hotkey>(), Err(HotkeyError::NoTrigger));
        assert!(matches!(
            "Hyper+F8".parse::<Hotkey>(),
            Err(HotkeyError::Unknown(_))
        ));
        assert!(matches!(
            "F25".parse::<Hotkey>(),
            Err(HotkeyError::Unknown(_))
        ));
        for refused in ["Left Click", "Ctrl+Right Click", "Esc"] {
            assert!(
                matches!(refused.parse::<Hotkey>(), Err(HotkeyError::NotBindable(_))),
                "{refused}"
            );
        }
    }

    #[test]
    fn the_most_specific_held_binding_wins() {
        let bindings = [(parse("F8"), "plain"), (parse("Shift+F8"), "shifted")];
        let f8 = Trigger::Key(0x77);
        assert_eq!(pick(&bindings, f8, Modifiers::NONE), Some(&"plain"));
        assert_eq!(pick(&bindings, f8, Modifiers::SHIFT), Some(&"shifted"));
        assert_eq!(
            pick(&bindings, f8, Modifiers::CTRL),
            Some(&"plain"),
            "sprinting or crouching with a modifier still saves"
        );
        assert_eq!(pick(&bindings, Trigger::Key(0x78), Modifiers::NONE), None);
        let only_ctrl = [(parse("Ctrl+F8"), "ctrl")];
        assert_eq!(
            pick(&only_ctrl, f8, Modifiers::NONE),
            None,
            "its modifier isn't held"
        );
    }

    #[test]
    fn repeats_and_releases_are_not_presses() {
        let now = Instant::now();
        let mut held = Held::default();
        assert_eq!(
            held.apply(Input::KeyDown(0x10), now),
            Change::Modifiers(Modifiers::SHIFT)
        );
        assert_eq!(
            held.apply(Input::KeyDown(0xA0), now),
            Change::Nothing,
            "the same Shift"
        );
        assert_eq!(
            held.apply(Input::KeyDown(0x77), now),
            Change::Pressed(Trigger::Key(0x77), Modifiers::SHIFT)
        );
        assert_eq!(
            held.apply(Input::KeyDown(0x77), now),
            Change::Nothing,
            "auto-repeat"
        );
        assert_eq!(held.apply(Input::KeyUp(0x77), now), Change::Nothing);
        assert_eq!(
            held.apply(Input::MouseDown(MouseButton::Back), now),
            Change::Pressed(Trigger::Mouse(MouseButton::Back), Modifiers::SHIFT)
        );
        assert_eq!(
            held.apply(Input::KeyUp(0x10), now),
            Change::Modifiers(Modifiers::NONE)
        );
        assert_eq!(
            held.apply(Input::KeyDown(0x77), now),
            Change::Pressed(Trigger::Key(0x77), Modifiers::NONE),
            "pressed again after letting go"
        );

        held.apply(Input::KeyDown(0x5B), now);
        held.correct(Modifiers::NONE);
        assert_eq!(
            held.modifiers(),
            Modifiers::NONE,
            "a Win release lost to the lock screen"
        );
    }

    #[test]
    fn a_missed_release_does_not_swallow_the_next_press() {
        let start = Instant::now();
        let f9 = Input::KeyDown(0x78);
        let pressed = Change::Pressed(Trigger::Key(0x78), Modifiers::NONE);
        let mut held = Held::default();
        assert_eq!(held.apply(f9, start), pressed);
        let mut at = start;
        for _ in 0..10 {
            at += Duration::from_millis(400);
            assert_eq!(held.apply(f9, at), Change::Nothing);
        }
        // The release went to a UAC prompt. Seconds later the key is pressed again.
        assert_eq!(held.apply(f9, at + Duration::from_secs(5)), pressed);

        let side = Input::MouseDown(MouseButton::Back);
        let clicked = Change::Pressed(Trigger::Mouse(MouseButton::Back), Modifiers::NONE);
        assert_eq!(held.apply(side, start), clicked);
        assert_eq!(
            held.apply(side, start + Duration::from_millis(200)),
            clicked
        );
    }

    #[test]
    fn picking_a_key() {
        let press = |code, held| Change::Pressed(Trigger::Key(code), held);
        assert_eq!(
            picking(Change::Modifiers(Modifiers::CTRL)),
            Some(Pick::Waiting(Modifiers::CTRL))
        );
        assert_eq!(
            picking(press(0x77, Modifiers::CTRL)),
            Some(Pick::Picked(parse("Ctrl+F8")))
        );
        assert_eq!(
            picking(press(ESCAPE, Modifiers::NONE)),
            Some(Pick::Cancelled)
        );
        assert_eq!(
            picking(press(BACKSPACE, Modifiers::NONE)),
            Some(Pick::Cleared)
        );
        assert_eq!(
            picking(press(BACKSPACE, Modifiers::CTRL)),
            Some(Pick::Picked(parse("Ctrl+Backspace")))
        );
        assert_eq!(
            picking(Change::Pressed(
                Trigger::Mouse(MouseButton::Left),
                Modifiers::NONE
            )),
            None,
            "clicking around while picking"
        );
        assert_eq!(
            picking(Change::Pressed(
                Trigger::Mouse(MouseButton::Forward),
                Modifiers::NONE
            )),
            Some(Pick::Picked(parse("Mouse 5")))
        );
        assert_eq!(picking(Change::Nothing), None);
    }
}
