// SPDX-License-Identifier: GPL-3.0-or-later
// Copyright (C) 2026 JuicyMangoCode
// Additional terms under section 7 of the GPL apply. See the NOTICE file.

//! The Clips tab: the list the recorder reports, your favorites, and what you do to clips
//! here (favorite, rename, delete). Only touched on the UI thread.

#![allow(
    clippy::missing_const_for_thread_local,
    reason = "the initializer is const; clippy misreports it when std is rebuilt (-Zbuild-std)"
)]

use std::cell::RefCell;
use std::collections::{HashMap, HashSet};
use std::fmt::Write as _;
use std::path::{Path, PathBuf};

use feather_core::bookmarks::{self, Bookmarks};
use feather_core::control::ClipEntry;
use feather_core::library::{Library, clip_name};
use feather_core::thumbs;
use feather_win::shell::{self, Deleted};
use feather_win::thumbs::Picture;
use slint::{ComponentHandle, Image, Model, ModelRc, SharedString, VecModel};

use super::generated::{AppWindow, ClipRow};
use super::thumbs::{Job, Worker};
use super::{notice, now_ms};
use crate::browse::{self, Item, Kind, Sort, View};
use crate::form;

#[derive(Default)]
struct State {
    clips: Vec<ClipEntry>,
    library: Library,
    library_path: Option<PathBuf>,
    pictures: HashMap<String, Image>,
    asked: HashSet<String>,
    worker: Option<Worker>,
    marks_dir: Option<PathBuf>,
    /// How many bookmarks each clip has, by file name; clips with none are left out.
    marks: HashMap<String, usize>,
    selected: HashSet<PathBuf>,
    anchor: Option<PathBuf>,
    shown: Vec<PathBuf>,
}

thread_local! {
    static STATE: RefCell<State> = RefCell::new(State::default());
}

fn library_path() -> Option<PathBuf> {
    std::env::var_os("APPDATA").map(|dir| PathBuf::from(dir).join("Feather").join("library.toml"))
}

/// Loads the favorites. A broken file is reported and left alone (not overwritten) until
/// it is fixed.
pub(super) fn init(ui: &AppWindow) {
    STATE.with_borrow_mut(|state| state.marks_dir = bookmarks::folder());
    let path = library_path();
    let library = match path.as_deref().map(Library::load) {
        Some(Ok(library)) => library,
        Some(Err(error)) => {
            notice(ui, &format!("Favorites could not be read: {error}"), true);
            STATE.with_borrow_mut(|state| state.library_path = None);
            return;
        }
        None => Library::default(),
    };
    STATE.with_borrow_mut(|state| {
        state.library = library;
        state.library_path = path;
    });
}

pub(super) fn marks_dir() -> Option<PathBuf> {
    STATE.with_borrow(|state| state.marks_dir.clone())
}

pub(super) fn marks_changed(ui: &AppWindow, name: &str, count: usize) {
    STATE.with_borrow_mut(|state| set_count(state, name, count));
    render(ui);
}

fn set_count(state: &mut State, name: &str, count: usize) {
    if count == 0 {
        state.marks.remove(name);
    } else {
        state.marks.insert(name.to_owned(), count);
    }
}

/// Starts the thumbnail thread. Separate from [`init`] so a broken favorites file doesn't
/// also cost the pictures.
pub(super) fn start_thumbnails(ui: &AppWindow) {
    let worker = Worker::start(ui.as_weak(), picture_ready);
    STATE.with_borrow_mut(|state| state.worker = worker);
}

fn thumb_name(clip: &ClipEntry) -> String {
    thumbs::file_name(clip.bytes, clip.modified_ms)
}

/// A thumbnail finished: keep it and put it in its row, without rebuilding the list.
fn picture_ready(ui: &AppWindow, thumb: String, picture: &Picture) {
    let image = super::thumbs::image(picture);
    // Clips with the same size and time (copies) share a thumbnail: fill in every row.
    let paths: HashSet<String> = STATE.with_borrow_mut(|state| {
        let paths = state
            .clips
            .iter()
            .filter(|clip| thumb_name(clip) == thumb)
            .map(|clip| clip.path.display().to_string())
            .collect();
        state.pictures.insert(thumb, image.clone());
        paths
    });
    // The Clips tab's rows and the Status tab's latest clips both show it.
    for rows in [ui.get_clips(), ui.get_recent_clips()] {
        for index in 0..rows.row_count() {
            if let Some(mut row) = rows
                .row_data(index)
                .filter(|row| paths.contains(row.path.as_str()))
            {
                row.thumb = image.clone();
                rows.set_row_data(index, row);
            }
        }
    }
}

pub(super) fn set(ui: &AppWindow, clips: Vec<ClipEntry>) {
    STATE.with_borrow_mut(|state| {
        state.clips = clips;
        state.marks = state
            .marks_dir
            .as_deref()
            .map(bookmarks::counts)
            .unwrap_or_default();
        // The list is complete, so thumbnails of clips that are gone can go too.
        let live: HashSet<String> = state.clips.iter().map(thumb_name).collect();
        state.pictures.retain(|name, _| live.contains(name));
        if let Some(worker) = &state.worker {
            worker.tidy(live);
        }
    });
    render(ui);
}

pub(super) fn added(ui: &AppWindow, clip: ClipEntry) {
    STATE.with_borrow_mut(|state| {
        let count = state
            .marks_dir
            .as_deref()
            .and_then(|dir| Bookmarks::load(&bookmarks::file_for(dir, &clip.name)).ok())
            .map_or(0, |marks| marks.len());
        set_count(state, &clip.name, count);
        state.clips.retain(|c| c.path != clip.path);
        state.clips.insert(0, clip);
    });
    render(ui);
}

fn view(ui: &AppWindow) -> View {
    let game = ui.get_clips_game();
    View {
        search: ui.get_clips_search().into(),
        kind: Kind::from_label(ui.get_clips_kind().as_str()),
        game: (game.as_str() != ALL_GAMES).then(|| game.into()),
        sort: Sort::from_label(ui.get_clips_sort().as_str()),
    }
}

const ALL_GAMES: &str = "All games";

pub(super) fn init_toolbar(ui: &AppWindow) {
    let labels = |labels: &[&str]| {
        ModelRc::new(VecModel::from(
            labels
                .iter()
                .map(|label| SharedString::from(*label))
                .collect::<Vec<_>>(),
        ))
    };
    let kinds: Vec<&str> = Kind::LABELS.iter().map(|(_, label)| *label).collect();
    let sorts: Vec<&str> = Sort::LABELS.iter().map(|(_, label)| *label).collect();
    ui.set_clips_kinds(labels(&kinds));
    ui.set_clips_sorts(labels(&sorts));
    ui.set_clips_kind(kinds[0].into());
    ui.set_clips_sort(sorts[0].into());
    ui.set_clips_games(labels(&[ALL_GAMES]));
    ui.set_clips_game(ALL_GAMES.into());
}

/// Redraws the list as the toolbar asks for it: searched, filtered, sorted, with headings
/// between groups and the ticks of the selection.
pub(super) fn render(ui: &AppWindow) {
    let view = view(ui);
    let now = now_ms();
    STATE.with_borrow_mut(|state| {
        ask_for_thumbnails(state);
        let live: HashSet<&PathBuf> = state.clips.iter().map(|clip| &clip.path).collect();
        state.selected.retain(|path| live.contains(path));

        let items: Vec<Item<'_>> = state
            .clips
            .iter()
            .map(|clip| Item {
                clip,
                favorite: state.library.is_favorite(&clip.name),
                marks: state.marks.get(&clip.name).copied().unwrap_or(0),
            })
            .collect();
        let shown = browse::arrange(&items, &view);
        let mut last_heading = "";
        let rows: Vec<ClipRow> = shown
            .iter()
            .map(|item| {
                let clip = item.clip;
                let heading = browse::heading(view.sort, clip.modified_ms, now);
                let starts_group = heading != last_heading;
                last_heading = heading;
                ClipRow {
                    name: clip.name.clone().into(),
                    size: form::size(clip.bytes).into(),
                    age: form::age(clip.modified_ms, now).into(),
                    path: clip.path.display().to_string().into(),
                    favorite: item.favorite,
                    marks: form::bookmark_count(item.marks).into(),
                    thumb: state
                        .pictures
                        .get(&thumb_name(clip))
                        .cloned()
                        .unwrap_or_default(),
                    selected: state.selected.contains(&clip.path),
                    heading: if starts_group { heading } else { "" }.into(),
                    recording: browse::is_recording(&clip.name),
                }
            })
            .collect();
        let shown_paths: Vec<PathBuf> = shown.iter().map(|item| item.clip.path.clone()).collect();
        let shown_bytes: u64 = shown.iter().map(|item| item.clip.bytes).sum();
        let total: u64 = state.clips.iter().map(|c| c.bytes).sum();
        let favorites = items.iter().filter(|item| item.favorite).count();

        let mut games = vec![SharedString::from(ALL_GAMES)];
        games.extend(
            browse::games(&state.clips)
                .into_iter()
                .map(SharedString::from),
        );
        if !games.iter().any(|game| *game == ui.get_clips_game()) {
            ui.set_clips_game(ALL_GAMES.into());
        }
        ui.set_clips_games(ModelRc::new(VecModel::from(games)));

        let summary = if shown.len() == state.clips.len() {
            form::clips_summary(state.clips.len(), total, favorites)
        } else {
            format!(
                "Showing {} of {}",
                form::clips_summary(shown.len(), shown_bytes, 0),
                form::clips_summary(state.clips.len(), total, 0)
            )
        };
        ui.set_clips_summary(summary.into());
        ui.set_clips_count(i32::try_from(state.clips.len()).unwrap_or(i32::MAX));
        ui.set_clips(ModelRc::new(VecModel::from(rows)));
        state.shown = shown_paths;
        show_selection(ui, state);

        let recent = recent_rows(state, now);
        ui.set_recent_clips(ModelRc::new(VecModel::from(recent)));
    });
}

fn ask_for_thumbnails(state: &mut State) {
    let mut jobs = Vec::new();
    for clip in &state.clips {
        let thumb = thumb_name(clip);
        if !state.pictures.contains_key(&thumb) && state.asked.insert(thumb.clone()) {
            jobs.push(Job {
                clip: clip.path.clone(),
                thumb,
            });
        }
    }
    if let Some(worker) = &state.worker {
        worker.make(jobs);
    }
}

fn recent_rows(state: &State, now: u64) -> Vec<ClipRow> {
    let mut newest: Vec<&ClipEntry> = state.clips.iter().collect();
    newest.sort_by_key(|clip| std::cmp::Reverse(clip.modified_ms));
    newest
        .into_iter()
        .take(4)
        .map(|clip| ClipRow {
            name: clip.name.clone().into(),
            size: form::size(clip.bytes).into(),
            age: form::age(clip.modified_ms, now).into(),
            path: clip.path.display().to_string().into(),
            thumb: state
                .pictures
                .get(&thumb_name(clip))
                .cloned()
                .unwrap_or_default(),
            ..ClipRow::default()
        })
        .collect()
}

/// The selection bar: how many clips are ticked and how big they are together.
fn show_selection(ui: &AppWindow, state: &State) {
    let bytes: u64 = state
        .clips
        .iter()
        .filter(|clip| state.selected.contains(&clip.path))
        .map(|clip| clip.bytes)
        .sum();
    let count = state.selected.len();
    ui.set_selection_count(i32::try_from(count).unwrap_or(i32::MAX));
    ui.set_selection_summary(
        match count {
            0 => String::new(),
            1 => format!("1 selected, {}", form::size(bytes)),
            n => format!("{n} selected, {}", form::size(bytes)),
        }
        .into(),
    );
}

/// Ticks or unticks a clip. With Shift, everything between it and the clip ticked before
/// is ticked too.
pub(super) fn select(ui: &AppWindow, path: &str, range: bool) {
    let path = PathBuf::from(path);
    STATE.with_borrow_mut(|state| {
        let position = |wanted: &PathBuf| state.shown.iter().position(|p| p == wanted);
        let ends = state
            .anchor
            .as_ref()
            .filter(|_| range)
            .and_then(&position)
            .zip(position(&path));
        if let Some((from, to)) = ends {
            let (first, last) = (from.min(to), from.max(to));
            let between: Vec<PathBuf> = state.shown[first..=last].to_vec();
            state.selected.extend(between);
        } else if !state.selected.remove(&path) {
            state.selected.insert(path.clone());
        }
        state.anchor = Some(path);
    });
    render(ui);
}

pub(super) fn select_all(ui: &AppWindow) {
    STATE.with_borrow_mut(|state| {
        let shown = state.shown.clone();
        state.selected.extend(shown);
    });
    render(ui);
}

pub(super) fn clear_selection(ui: &AppWindow) {
    STATE.with_borrow_mut(|state| {
        state.selected.clear();
        state.anchor = None;
    });
    render(ui);
}

pub(super) fn only_selected() -> Option<PathBuf> {
    STATE.with_borrow(|state| {
        let mut ticked = state.selected.iter();
        ticked.next().filter(|_| ticked.next().is_none()).cloned()
    })
}

pub(super) fn rename_selected(ui: &AppWindow) {
    if let Some(path) = only_selected() {
        start_rename(ui, &path.display().to_string());
    }
}

/// Stars every ticked clip, or unstars them all if every one is starred already.
pub(super) fn favorite_selected(ui: &AppWindow) {
    let saved = STATE.with_borrow_mut(|state| {
        let names: Vec<String> = state
            .clips
            .iter()
            .filter(|clip| state.selected.contains(&clip.path))
            .map(|clip| clip.name.clone())
            .collect();
        let star = !names.iter().all(|name| state.library.is_favorite(name));
        for name in &names {
            state.library.set_favorite(name, star);
        }
        save(state)
    });
    if let Err(error) = saved {
        notice(ui, &format!("Favorites could not be saved: {error}"), true);
    }
    render(ui);
}

/// Moves every ticked clip to the Recycle Bin, one after another on a worker thread, then
/// says how it went in one line.
pub(super) fn delete_selected(ui: &AppWindow) {
    let paths: Vec<PathBuf> = STATE.with_borrow(|state| {
        state
            .shown
            .iter()
            .filter(|path| state.selected.contains(*path))
            .cloned()
            .collect()
    });
    if paths.is_empty() {
        return;
    }
    let weak = ui.as_weak();
    let spawned = std::thread::Builder::new()
        .name("delete clips".into())
        .spawn(move || {
            let results: Vec<(PathBuf, feather_win::Result<Deleted>)> = paths
                .into_iter()
                .map(|path| {
                    let result = shell::recycle(&path);
                    (path, result)
                })
                .collect();
            let _ = weak.upgrade_in_event_loop(move |ui| deleted_many(&ui, results));
        });
    if let Err(error) = spawned {
        notice(ui, &format!("Could not delete: {error}"), true);
    }
}

fn deleted_many(ui: &AppWindow, results: Vec<(PathBuf, feather_win::Result<Deleted>)>) {
    let (mut gone, mut kept, mut failed) = (0_usize, 0_usize, Vec::new());
    let saved = STATE.with_borrow_mut(|state| {
        let mut favorites_changed = false;
        for (path, result) in results {
            match result {
                Ok(Deleted::Done) => {
                    gone += 1;
                    favorites_changed |= forget(state, &path);
                }
                Ok(Deleted::Kept) => kept += 1,
                Err(error) => failed.push(format!("{}: {error}", name_of(&path))),
            }
        }
        if favorites_changed {
            save(state)
        } else {
            Ok(())
        }
    });
    let clips = |n: usize| {
        if n == 1 {
            "1 clip".to_owned()
        } else {
            format!("{n} clips")
        }
    };
    let mut message = format!("Moved {} to the Recycle Bin.", clips(gone));
    if kept > 0 {
        let _ = write!(message, " Kept {}.", clips(kept));
    }
    if let Some(first) = failed.first() {
        let _ = write!(
            message,
            " {} could not be deleted ({first}).",
            clips(failed.len())
        );
    }
    if let Err(error) = saved {
        let _ = write!(message, " Favorites could not be saved: {error}.");
        notice(ui, &message, true);
    } else {
        notice(ui, &message, !failed.is_empty());
    }
    render(ui);
}

/// Drops a deleted clip from the list, its bookmarks and the favorites. Returns whether
/// the favorites changed.
fn forget(state: &mut State, path: &Path) -> bool {
    let name = name_of(path);
    state.clips.retain(|c| c.path != path);
    state.selected.remove(path);
    if state.marks.remove(&name).is_some()
        && let Some(dir) = &state.marks_dir
        && let Err(error) = bookmarks::forget(dir, &name)
    {
        eprintln!("bookmarks of {name} not removed: {error}");
    }
    let was_favorite = state.library.is_favorite(&name);
    state.library.forget(&name);
    was_favorite
}

fn name_of(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

pub(super) fn toggle_favorite(ui: &AppWindow, path: &str) {
    let name = name_of(Path::new(path));
    let saved = STATE.with_borrow_mut(|state| {
        let favorite = !state.library.is_favorite(&name);
        state.library.set_favorite(&name, favorite);
        save(state)
    });
    if let Err(error) = saved {
        notice(ui, &format!("Favorites could not be saved: {error}"), true);
    }
    render(ui);
}

fn save(state: &State) -> std::io::Result<()> {
    match &state.library_path {
        Some(path) => state.library.save(path),
        None => Err(std::io::Error::other(
            "the favorites file is missing or broken",
        )),
    }
}

/// Moves a clip to the Recycle Bin, on a worker thread (Windows may ask about a clip too
/// big for the bin), then updates the list.
pub(super) fn delete(ui: &AppWindow, path: &str) {
    let path = PathBuf::from(path);
    let weak = ui.as_weak();
    let spawned = std::thread::Builder::new()
        .name("delete clip".into())
        .spawn(move || {
            let result = shell::recycle(&path);
            let _ = weak.upgrade_in_event_loop(move |ui| deleted(&ui, &path, result));
        });
    if let Err(error) = spawned {
        notice(ui, &format!("Could not delete: {error}"), true);
    }
}

fn deleted(ui: &AppWindow, path: &Path, result: feather_win::Result<Deleted>) {
    let name = name_of(path);
    match result {
        Ok(Deleted::Done) => {
            let saved = STATE.with_borrow_mut(|state| {
                if forget(state, path) {
                    save(state)
                } else {
                    Ok(())
                }
            });
            if let Err(error) = saved {
                notice(ui, &format!("Favorites could not be saved: {error}"), true);
            } else {
                notice(
                    ui,
                    &format!(
                        "Moved {name} to the Recycle Bin. Restore it from there if that was a mistake."
                    ),
                    false,
                );
            }
            render(ui);
        }
        Ok(Deleted::Kept) => notice(ui, &format!("Kept {name}."), false),
        Err(error) => notice(ui, &format!("Could not delete {name}: {error}"), true),
    }
}

pub(super) fn start_rename(ui: &AppWindow, path: &str) {
    super::trim::cancel(ui);
    let name = name_of(Path::new(path));
    let stem = name
        .len()
        .checked_sub(4)
        .filter(|&i| name.is_char_boundary(i) && name[i..].eq_ignore_ascii_case(".mp4"))
        .map_or(name.as_str(), |i| &name[..i])
        .to_owned();
    ui.set_rename_error(SharedString::new());
    ui.set_rename_text(stem.into());
    ui.set_rename_path(path.into());
}

/// Applies the rename bar. Refused names keep the bar open with the reason.
pub(super) fn confirm_rename(ui: &AppWindow) {
    let old = PathBuf::from(ui.get_rename_path().as_str());
    let new_name = match clip_name(ui.get_rename_text().as_str()) {
        Ok(name) => name,
        Err(error) => {
            ui.set_rename_error(capitalized(&error.to_string()).into());
            return;
        }
    };
    let old_name = name_of(&old);
    if new_name == old_name {
        cancel_rename(ui);
        return;
    }
    let new = old.with_file_name(&new_name);
    if let Err(error) = shell::rename(&old, &new) {
        ui.set_rename_error(capitalized(&error.to_string()).into());
        return;
    }
    let saved = STATE.with_borrow_mut(|state| {
        if let Some(clip) = state.clips.iter_mut().find(|c| c.path == old) {
            clip.name.clone_from(&new_name);
            clip.path.clone_from(&new);
        }
        if let Some(dir) = &state.marks_dir
            && let Err(error) = bookmarks::renamed(dir, &old_name, &new_name)
        {
            eprintln!("bookmarks of {old_name} not moved: {error}");
        }
        if let Some(count) = state.marks.remove(&old_name) {
            state.marks.insert(new_name.clone(), count);
        }
        let was_favorite = state.library.is_favorite(&old_name);
        state.library.renamed(&old_name, &new_name);
        if was_favorite { save(state) } else { Ok(()) }
    });
    cancel_rename(ui);
    match saved {
        Ok(()) => notice(ui, &format!("Renamed to {new_name}."), false),
        Err(error) => notice(
            ui,
            &format!("Renamed, but favorites could not be saved: {error}"),
            true,
        ),
    }
    render(ui);
}

pub(super) fn cancel_rename(ui: &AppWindow) {
    ui.set_rename_path(SharedString::new());
    ui.set_rename_error(SharedString::new());
}

fn capitalized(text: &str) -> String {
    let mut chars = text.chars();
    chars.next().map_or_else(String::new, |first| {
        first.to_uppercase().chain(chars).collect()
    })
}
