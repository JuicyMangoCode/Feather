// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! Picking hotkeys in settings. The recorder does the listening (it hears keys the way
//! it will in a game, mouse side buttons included); the window shows each step and
//! puts the picked key in the form, which Apply saves like any other setting.

use std::path::PathBuf;
use std::rc::Rc;

use feather_core::control::{KeyCapture, Request};
use feather_core::hotkey::Hotkey;
use slint::{ComponentHandle, ModelRc, SharedString, VecModel};

use super::{AppWindow, call};
use crate::form::NO_KEY;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Field {
    Clip,
    Record,
    Bookmark,
    Screenshot,
}

impl Field {
    fn from_index(index: i32) -> Option<Self> {
        match index {
            0 => Some(Self::Clip),
            1 => Some(Self::Record),
            2 => Some(Self::Bookmark),
            3 => Some(Self::Screenshot),
            _ => None,
        }
    }

    const fn job(self) -> &'static str {
        match self {
            Self::Clip => "saves a clip",
            Self::Record => "starts and stops recording",
            Self::Bookmark => "bookmarks the moment",
            Self::Screenshot => "takes a screenshot",
        }
    }

    const fn optional(self) -> bool {
        matches!(self, Self::Bookmark | Self::Screenshot)
    }

    fn get(self, ui: &AppWindow) -> SharedString {
        match self {
            Self::Clip => ui.get_s_hotkey(),
            Self::Record => ui.get_s_record_hotkey(),
            Self::Bookmark => ui.get_s_bookmark_hotkey(),
            Self::Screenshot => ui.get_s_screenshot_hotkey(),
        }
    }

    fn set(self, ui: &AppWindow, key: &str) {
        let key = SharedString::from(key);
        match self {
            Self::Clip => ui.set_s_hotkey(key),
            Self::Record => ui.set_s_record_hotkey(key),
            Self::Bookmark => ui.set_s_bookmark_hotkey(key),
            Self::Screenshot => ui.set_s_screenshot_hotkey(key),
        }
    }

    const ALL: [Self; 4] = [Self::Clip, Self::Record, Self::Bookmark, Self::Screenshot];
}

pub(super) fn connect(window: &AppWindow, connection_file: &Rc<PathBuf>) {
    let weak = window.as_weak();
    let file = Rc::clone(connection_file);
    window.on_key_capture_start(move |index| {
        let Some(ui) = weak.upgrade() else {
            return;
        };
        if Field::from_index(index).is_none() {
            return;
        }
        ui.set_key_capturing(index);
        ui.set_key_held(ModelRc::default());
        note(&ui, "", false);
        call(&weak, &file, Request::CaptureKey, move |ui, result| {
            if let Err(error) = result {
                ui.set_key_capturing(-1);
                note(ui, &format!("Couldn't listen for a key: {error}"), true);
            }
        });
    });
    let weak = window.as_weak();
    let file = Rc::clone(connection_file);
    window.on_key_capture_cancel(move || {
        if let Some(ui) = weak.upgrade() {
            ui.set_key_capturing(-1);
        }
        call(&weak, &file, Request::CancelKeyCapture, |_, _| {});
    });
}

pub(super) fn captured(ui: &AppWindow, step: KeyCapture) {
    let Some(field) = Field::from_index(ui.get_key_capturing()) else {
        return;
    };
    match step {
        KeyCapture::Waiting { held } => {
            let held: Vec<SharedString> = held.into_iter().map(SharedString::from).collect();
            ui.set_key_held(ModelRc::new(VecModel::from(held)));
            return;
        }
        KeyCapture::Picked { key } => take(ui, field, &key),
        KeyCapture::Cleared if field.optional() => {
            field.set(ui, NO_KEY);
            changed(ui);
            note(ui, "That key is off now. Pick one any time.", false);
        }
        KeyCapture::Cleared => note(
            ui,
            &format!("The key that {} can't be empty.", field.job()),
            true,
        ),
        KeyCapture::Cancelled => {}
        KeyCapture::TimedOut => note(ui, "Nothing was pressed, so the key stays.", false),
    }
    ui.set_key_capturing(-1);
}

fn take(ui: &AppWindow, field: Field, key: &str) {
    let picked: Option<Hotkey> = key.parse().ok();
    let clash = Field::ALL
        .into_iter()
        .filter(|other| *other != field)
        .find(|other| picked.is_some() && read(other.get(ui).as_str()) == picked);
    if let Some(other) = clash {
        note(
            ui,
            &format!(
                "{key} already {}. Pick another key, or change that one first.",
                other.job()
            ),
            true,
        );
        return;
    }
    field.set(ui, key);
    changed(ui);
    note(ui, "", false);
}

pub(super) fn recorder_gone(ui: &AppWindow) {
    ui.set_key_capturing(-1);
}

pub(super) fn show(ui: &AppWindow) {
    for field in Field::ALL {
        let caps: Vec<SharedString> = read(field.get(ui).as_str())
            .map(|key| key.parts().into_iter().map(SharedString::from).collect())
            .unwrap_or_default();
        let caps = ModelRc::new(VecModel::from(caps));
        match field {
            Field::Clip => ui.set_clip_caps(caps),
            Field::Record => ui.set_record_caps(caps),
            Field::Bookmark => ui.set_bookmark_caps(caps),
            Field::Screenshot => ui.set_screenshot_caps(caps),
        }
    }
}

fn read(text: &str) -> Option<Hotkey> {
    if text == NO_KEY {
        None
    } else {
        text.parse().ok()
    }
}

fn changed(ui: &AppWindow) {
    show(ui);
    ui.set_settings_dirty(true);
}

fn note(ui: &AppWindow, text: &str, error: bool) {
    ui.set_key_note(text.into());
    ui.set_key_note_error(error);
}
