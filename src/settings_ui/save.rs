//! Saving: merging the edits into the config on disk, persisting the Zone and
//! the live re-apply to running games.

use super::{SettingsState, SettingsUiError, TickContext};
use crate::autostart::AutostartError;
use crate::placement;
use crate::profile_store;
use crate::profile_store::{Config, HotkeyBindings, TrackedGame, Zone};
use crate::win32;
use crate::zone_overlay::ZoneEditorResult;
use std::path::{Path, PathBuf};

/// The non-blocking status-line message shown for a tracked game whose live
/// re-apply attempt failed -- e.g. the window couldn't be
/// repositioned because of an access-denied error. The Zone itself was already
/// saved (the overlay persists it on Save); the message just explains that
/// the game will pick it up the next time it is applied (launch, hotkey or
/// tray "Apply to Window") instead of immediately.
///
/// Pure string formatting -- no OS dependency -- so it's unit tested in
/// complete isolation from the live re-apply attempt that decides whether to
/// show it.
fn live_apply_failure_message(display_name: &str) -> String {
    format!(
        "couldn't reposition {display_name} live -- the saved Zone will be used the next time it launches or you apply it"
    )
}

/// The config to persist when the Zone changes on its own (overlay Save or
/// Clear): the on-disk `config` with only its Zone replaced, so every other
/// field -- including edits Settings has not saved yet, which are not in
/// `config` -- is left exactly as it is on disk.
fn config_with_zone(mut config: Config, zone: Option<Zone>) -> Config {
    config.zone = zone;
    config
}

/// Persists `zone` to `config_dir` immediately (load, replace the Zone, save),
/// so the on-disk Zone -- which the background re-apply paths read -- never
/// disagrees with the Zone applied to running windows.
///
/// Returns the config as saved, so callers act on the on-disk taskbar settings
/// (`hide_taskbar_on_apply`, `taskbar_hide_mode`) rather than on unsaved
/// Settings state.
pub(crate) fn persist_zone(
    config_dir: &Path,
    zone: Option<Zone>,
) -> Result<Config, SettingsUiError> {
    let saved = profile_store::update(config_dir, |config| {
        *config = config_with_zone(std::mem::take(config), zone);
        config.clone()
    })
    .map_err(SettingsUiError::Config)?;
    // In the Settings child: the tray process caches the config, so it must
    // learn that the file changed.
    crate::settings_link::config_changed();
    Ok(saved)
}

/// The config to persist when the zone editor's Save and Exit lands: the
/// on-disk `config` with the Zone and the "Hide taskbar when the Zone is
/// applied" flag replaced together, everything else left as it is on disk.
fn config_with_editor_result(mut config: Config, result: ZoneEditorResult) -> Config {
    config.zone = Some(result.zone);
    config.hide_taskbar_on_apply = result.hide_taskbar_on_apply;
    config
}

/// Persists the zone editor's outcome -- the Zone and the hide-taskbar flag --
/// in a single config write (load, replace both, save), so the two can never
/// be saved apart.
///
/// Returns the config as saved, like [`persist_zone`].
pub(crate) fn persist_editor_result(
    config_dir: &Path,
    result: ZoneEditorResult,
) -> Result<Config, SettingsUiError> {
    let saved = profile_store::update(config_dir, |config| {
        *config = config_with_editor_result(std::mem::take(config), result);
        config.clone()
    })
    .map_err(SettingsUiError::Config)?;
    // The tray process caches the config (and reads `hide_taskbar_on_apply`
    // from it at apply time), so it must learn that the file changed.
    crate::settings_link::config_changed();
    Ok(saved)
}

/// Persists whatever the zone editor returned: a Save (Some) is written with
/// [persist_editor_result] and handed back so the caller can adopt it; a
/// Cancel or close (None) writes nothing. The one place that decides whether
/// the editor's outcome touches the config, shared by the Settings and
/// first-run paths.
pub(crate) fn persist_editor_outcome(
    config_dir: &Path,
    outcome: Option<ZoneEditorResult>,
) -> Result<Option<ZoneEditorResult>, SettingsUiError> {
    match outcome {
        Some(result) => persist_editor_result(config_dir, result).map(|_| Some(result)),
        None => Ok(None),
    }
}

/// Live re-applies the Zone on disk to every running tracked game in `games`
/// through [`placement::apply_zone`] (the Zone is shared, so a new one affects
/// all of them). Returns one status-line message per game whose re-apply
/// failed -- an empty list if every game either isn't running, was skipped
/// (e.g. refused by the eligibility filter; logged) or was repositioned.
///
/// A game that isn't running is skipped *before* any Zone resolution, so a
/// saved Zone that no longer fits the monitor never surfaces as a failure for a
/// game that was never running; its setting still applies on its next
/// launch/hotkey/tray-apply.
///
/// OS-facing -- not exercised by this crate's automated tests; the
/// orchestration is tested in `placement`, and
/// [`live_apply_failure_message`] is the pure message text.
pub(crate) fn live_reapply_all(config_dir: &Path, games: &[TrackedGame]) -> Vec<String> {
    games
        .iter()
        .filter_map(|game| {
            let hwnd = win32::resolve_running_window(&game.exe_path)?;
            let outcome = placement::apply_zone(config_dir, hwnd, placement::Trigger::LiveReapply);
            live_apply_status(&game.display_name, &outcome)
        })
        .collect()
}

/// The status-line message for one live re-apply [`placement::Outcome`], if it
/// warrants one.
fn live_apply_status(display_name: &str, outcome: &placement::Outcome) -> Option<String> {
    match outcome {
        placement::Outcome::Applied
        | placement::Outcome::Skipped
        | placement::Outcome::Declined(_)
        | placement::Outcome::RetryIn(_)
        // Refused by the eligibility filter: it would be refused on the next
        // launch too, so the "used next launch" message would be wrong;
        // skipped silently (logged by placement).
        | placement::Outcome::Refused => None,
        placement::Outcome::Failed(e) if e.is_window_hung() => {
            Some(live_apply_hung_message(display_name))
        }
        placement::Outcome::RegionFailed | placement::Outcome::Failed(_) => {
            Some(live_apply_failure_message(display_name))
        }
    }
}

/// The status-line message for a game that was not responding at the live
/// re-apply (already logged once where the hang was found).
fn live_apply_hung_message(display_name: &str) -> String {
    format!(
        "{display_name} is not responding -- the saved Zone will be used the next time it launches or you apply it"
    )
}

/// Applies Save to the config `on_disk`: only the fields the user changed
/// (`edited` differs from `opened`, what Settings opened with) are written, so
/// anything the tray or hotkeys changed on disk in a field the user left alone
/// -- a tracked game, the game-cursor toggle, a setting -- is not overwritten
/// with Settings' stale copy. A changed tracked-games list is merged with the
/// disk (see [`merge_tracked_games`]); `cursor.enabled` follows
/// [`merge_cursor_enabled`].
pub(super) fn apply_saved_changes(
    opened: &Config,
    edited: Config,
    cursor_enabled_seen: bool,
    on_disk: &mut Config,
) {
    // Moves, not clones: every field of `edited` is used at most once.
    let Config {
        zone,
        hotkeys,
        tracked_games,
        taskbar_hide_mode,
        hide_taskbar_on_apply,
        cursor,
        update_mode,
        log_ui_hangs,
    } = edited;

    // The Zone is persisted immediately by the zone editor and "Clear", not by
    // Save, so Save never writes it (`on_disk.zone` stays as it is).
    let _ = zone;
    let HotkeyBindings {
        toggle_borderless,
        toggle_taskbar_autohide,
        toggle_game_cursor,
    } = hotkeys;
    if toggle_borderless != opened.hotkeys.toggle_borderless {
        on_disk.hotkeys.toggle_borderless = toggle_borderless;
    }
    if toggle_taskbar_autohide != opened.hotkeys.toggle_taskbar_autohide {
        on_disk.hotkeys.toggle_taskbar_autohide = toggle_taskbar_autohide;
    }
    if toggle_game_cursor != opened.hotkeys.toggle_game_cursor {
        on_disk.hotkeys.toggle_game_cursor = toggle_game_cursor;
    }
    if tracked_games != opened.tracked_games {
        let merged =
            merge_tracked_games(&opened.tracked_games, tracked_games, &on_disk.tracked_games);
        on_disk.tracked_games = merged;
    }
    if taskbar_hide_mode != opened.taskbar_hide_mode {
        on_disk.taskbar_hide_mode = taskbar_hide_mode;
    }
    if hide_taskbar_on_apply != opened.hide_taskbar_on_apply {
        on_disk.hide_taskbar_on_apply = hide_taskbar_on_apply;
    }
    // `cursor.enabled` is also flipped by the tray's hotkey, so it is judged
    // against what Settings last saw rather than what it opened with; the
    // other cursor fields only the user edits.
    let mut cursor = cursor;
    let enabled = merge_cursor_enabled(cursor_enabled_seen, cursor.enabled, on_disk.cursor.enabled);
    cursor.enabled = opened.cursor.enabled;
    if cursor != opened.cursor {
        on_disk.cursor = cursor;
    }
    on_disk.cursor.enabled = enabled;
    if update_mode != opened.update_mode {
        on_disk.update_mode = update_mode;
    }
    if log_ui_hangs != opened.log_ui_hangs {
        on_disk.log_ui_hangs = log_ui_hangs;
    }
}

/// The `cursor.enabled` Save writes. The game-cursor hotkey persists its toggle
/// straight to disk and tells Settings over the link, which can still be in
/// flight when Save is clicked. A checkbox that still shows what Settings last
/// saw (`seen`) was not touched by the user, so the value on disk (the newer
/// toggle) wins; one the user changed wins over the disk.
fn merge_cursor_enabled(seen: bool, edited: bool, on_disk: bool) -> bool {
    if edited == seen { on_disk } else { edited }
}

/// The tracked-games list Save writes. Settings edits its own copy
/// (`edited`), but the tray's "Apply to Window" can add games on disk while
/// Settings is open (the tray process keeps running meanwhile). A game that is on
/// disk (`on_disk`) but was not in the list Settings opened with (`opened`) was
/// added in the meantime and is appended to `edited` so Save doesn't lose it.
/// A game in `opened` but missing from `edited` was removed by the user in
/// Settings and stays removed; a game already in `edited` is never duplicated.
///
/// Known limits: per-game edits made on disk to a game already in `opened`
/// lose to Settings' copy, and a game removed in Settings counts as removed
/// even if it is re-tracked on disk, unless [`adopt_games_added_on_disk`]
/// re-adds it first (it does so for a pick, and for an unreadable pick when the
/// on-disk entry changed since the baseline).
///
/// Pure -- compares executable paths only.
fn merge_tracked_games(
    opened: &[TrackedGame],
    mut edited: Vec<TrackedGame>,
    on_disk: &[TrackedGame],
) -> Vec<TrackedGame> {
    for game in on_disk {
        let known_at_open = opened.iter().any(|g| g.exe_path == game.exe_path);
        let in_edited = edited.iter().any(|g| g.exe_path == game.exe_path);
        if !known_at_open && !in_edited {
            edited.push(game.clone());
        }
    }
    edited
}

/// Shows the games tracked on disk since Settings opened in the visible list
/// (`visible`, with the user's unsaved edits) while it is open: the same rule as
/// [`merge_tracked_games`], so edits to existing rows survive and a game
/// removed in Settings stays removed -- except the `picked` ones (executables
/// of windows the user just chose in "Apply to Window", an explicit action):
/// those reappear with their on-disk settings. A new game is also recorded in
/// `baseline_games` (the baseline's tracked games): it is on disk already, so a
/// later Apply writes nothing for it and Close leaves it alone, and neither
/// duplicates nor drops it.
///
/// `unreadable` means the tray could not read at least one picked window's
/// executable (`TrackedGamesChanged { picked: None }`), so which game that pick
/// re-tracked is unknown: any removed game whose on-disk entry differs from the
/// baseline's is taken to be it and re-added the same way, in addition to the
/// `picked` ones. Known trade-off: an unrelated on-disk change to a removed game
/// (an external config edit) resurrects it too, and a re-track that leaves the
/// entry identical to the baseline is not detected.
pub(super) fn adopt_games_added_on_disk(
    baseline_games: &mut Vec<TrackedGame>,
    visible: &mut Vec<TrackedGame>,
    on_disk: &[TrackedGame],
    picked: &[PathBuf],
    unreadable: bool,
) {
    let shown = visible.len();
    *visible = merge_tracked_games(baseline_games, std::mem::take(visible), on_disk);
    baseline_games.extend(visible[shown..].iter().cloned());

    let mut to_adopt: Vec<PathBuf> = picked.to_vec();
    if unreadable {
        to_adopt.extend(
            baseline_games
                .iter()
                .filter(|b| on_disk.iter().any(|d| d.exe_path == b.exe_path && d != *b))
                .map(|b| b.exe_path.clone()),
        );
    }

    for exe in &to_adopt {
        if visible.iter().any(|g| &g.exe_path == exe) {
            continue;
        }
        let Some(game) = on_disk.iter().find(|g| &g.exe_path == exe) else {
            continue;
        };
        visible.push(game.clone());
        match baseline_games.iter_mut().find(|g| &g.exe_path == exe) {
            Some(known) => *known = game.clone(),
            None => baseline_games.push(game.clone()),
        }
    }
}

/// What Settings compares the user's edits against: the config and the
/// "Start with Windows" choice as of Settings opening or, later, its last
/// successful Apply (see [`apply_settings`]).
pub(super) struct Baseline {
    pub(super) config: Config,
    pub(super) start_with_windows: bool,
}

impl Baseline {
    /// Whether `state` holds edits the baseline doesn't.
    pub(super) fn differs_from(&self, state: &SettingsState) -> bool {
        state.to_config() != self.config || state.start_with_windows != self.start_with_windows
    }

    /// Adopts a saved zone-editor session. The editor persisted the Zone and
    /// the hide-taskbar flag itself, so a later Apply neither reverts them nor
    /// shows them as unapplied edits.
    fn adopt_editor_result(&mut self, result: ZoneEditorResult) {
        self.config.zone = Some(result.zone);
        self.config.hide_taskbar_on_apply = result.hide_taskbar_on_apply;
    }
}

/// Takes a saved zone-editor session into both the edits and the Apply
/// baseline, so the editor's write is not an unapplied edit.
pub(super) fn adopt_editor_save(
    state: &mut SettingsState,
    baseline: &mut Baseline,
    result: ZoneEditorResult,
) {
    state.apply_editor_result(result);
    baseline.adopt_editor_result(result);
}

/// The edits an Apply writes.
struct SavedEdits {
    config: Config,
    start_with_windows: bool,
    cursor_seen: bool,
}

/// Snapshots the edits. Ticks once more first, so a game-cursor hotkey
/// toggle that landed after this frame's tick (but before the click was
/// handled) is adopted and not overwritten by the stale checkbox value.
fn take_edits(
    state: &mut SettingsState,
    on_tick: &mut dyn FnMut(TickContext) -> Option<bool>,
) -> SavedEdits {
    if let Some(enabled) = on_tick(state.tick_context()) {
        state.apply_external_cursor_enabled(enabled);
    }
    SavedEdits {
        config: state.to_config(),
        start_with_windows: state.start_with_windows,
        cursor_seen: state.cursor_enabled_seen,
    }
}

/// Persists the edits in `state` (Apply, and the first half of Save and
/// Exit); the window stays open. On success `baseline` becomes what was just
/// applied, so a later Apply or Save and Exit writes only what changed since
/// and Close discards only later edits. If the config write fails, `baseline`
/// is unchanged. If only the autostart write fails (a partial Apply), the
/// config baseline still advances, since those fields are on disk, and only
/// `start_with_windows` stays behind; the error is returned. After a partial
/// Apply, Close can no longer discard the fields already written.
///
/// Keeps what the tray and hotkeys changed on disk while Settings was open:
/// the merge and the write run under the store's cross-process lock (the tray
/// process writes the file too), and the read behind it always goes to the
/// file. A failure is surfaced rather than retried unmerged outside that lock.
/// `set_autostart` is only called on an actual change, so saving unrelated
/// settings never re-points an existing entry at whichever exe happens to be
/// running (e.g. a dev build).
pub(super) fn apply_settings(
    config_dir: &Path,
    baseline: &mut Baseline,
    state: &mut SettingsState,
    on_tick: &mut dyn FnMut(TickContext) -> Option<bool>,
    set_autostart: &mut dyn FnMut(bool) -> Result<(), AutostartError>,
) -> Result<(), SettingsUiError> {
    let edits = take_edits(state, on_tick);
    let applied = edits.config.clone();
    let saved = profile_store::update(config_dir, |on_disk| {
        apply_saved_changes(&baseline.config, edits.config, edits.cursor_seen, on_disk);
    })
    .map_err(SettingsUiError::Config);
    // Even after a failed write the tray process must not trust its cached copy.
    crate::settings_link::config_changed();
    saved?;
    // The config is on disk: the tray refreshes its hotkeys and cursor even if the
    // autostart write below fails.
    crate::settings_link::settings_applied();
    // What was just written is what Settings has now "seen" for the checkbox, or a
    // later untick would equal the stale value and lose to the disk. The baseline
    // advances now, before the autostart write, so a failure there cannot leave it
    // behind the disk.
    state.cursor_enabled_seen = applied.cursor.enabled;
    // The baseline is the applied edits, not the merged disk state: the three-way
    // merge then skips fields untouched since the last Apply, so tray changes survive.
    baseline.config = applied;
    if edits.start_with_windows != baseline.start_with_windows {
        set_autostart(edits.start_with_windows).map_err(SettingsUiError::Autostart)?;
        baseline.start_with_windows = edits.start_with_windows;
        // Re-sync the tray's "Start with Windows" check now that the registry holds the new value.
        crate::settings_link::settings_applied();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::profile_store::{TaskbarHideMode, UpdateMode};

    fn game(path: &str) -> TrackedGame {
        TrackedGame::new_for_cursor_setting(std::path::PathBuf::from(path), path.to_string(), true)
    }

    #[test]
    fn merge_tracked_games_keeps_a_game_added_on_disk_while_settings_was_open() {
        let opened = vec![game("a.exe")];
        let edited = vec![game("a.exe")];
        let on_disk = vec![game("a.exe"), game("b.exe")];

        let merged = merge_tracked_games(&opened, edited, &on_disk);

        assert_eq!(merged, vec![game("a.exe"), game("b.exe")]);
    }

    #[test]
    fn a_game_added_on_disk_shows_up_and_unsaved_edits_to_other_rows_survive() {
        let mut baseline = vec![game("a.exe")];
        let mut edited_a = game("a.exe");
        edited_a.auto_apply = !edited_a.auto_apply;
        let mut visible = vec![edited_a.clone()];

        adopt_games_added_on_disk(
            &mut baseline,
            &mut visible,
            &[game("a.exe"), game("b.exe")],
            &[],
            false,
        );

        assert_eq!(visible, vec![edited_a, game("b.exe")]);
        assert_eq!(baseline, vec![game("a.exe"), game("b.exe")]);
    }

    #[test]
    fn refreshing_twice_adds_a_game_once() {
        let mut baseline = Vec::new();
        let mut visible = Vec::new();
        let on_disk = [game("b.exe")];

        adopt_games_added_on_disk(&mut baseline, &mut visible, &on_disk, &[], false);
        adopt_games_added_on_disk(&mut baseline, &mut visible, &on_disk, &[], false);

        assert_eq!(visible, vec![game("b.exe")]);
        assert_eq!(baseline, vec![game("b.exe")]);
    }

    #[test]
    fn a_refresh_leaves_a_game_the_user_removed_but_did_not_pick_removed() {
        let mut baseline = vec![game("a.exe"), game("b.exe")];
        let mut visible = vec![game("a.exe")];

        adopt_games_added_on_disk(
            &mut baseline,
            &mut visible,
            &[game("a.exe"), game("b.exe")],
            &[],
            false,
        );

        assert_eq!(visible, vec![game("a.exe")]);
    }

    #[test]
    fn a_game_removed_then_picked_again_reappears_and_the_next_apply_keeps_it() {
        let mut baseline = vec![game("a.exe"), game("b.exe")];
        let mut visible = vec![game("a.exe")];
        let on_disk = vec![game("a.exe"), game("b.exe")];

        adopt_games_added_on_disk(
            &mut baseline,
            &mut visible,
            &on_disk,
            &[PathBuf::from("b.exe")],
            false,
        );

        assert_eq!(visible, vec![game("a.exe"), game("b.exe")]);
        assert_eq!(baseline, on_disk);
        let merged = merge_tracked_games(&baseline, visible, &on_disk);
        assert_eq!(merged, on_disk);
    }

    #[test]
    fn an_unreadable_pick_re_adds_a_removed_game_retracked_on_disk_and_apply_keeps_it() {
        let mut baseline = vec![game("a.exe"), game("b.exe")];
        let mut visible = vec![game("a.exe")];
        let mut retracked_b = game("b.exe");
        retracked_b.auto_apply = !retracked_b.auto_apply;
        let on_disk = vec![game("a.exe"), retracked_b];

        adopt_games_added_on_disk(&mut baseline, &mut visible, &on_disk, &[], true);

        assert_eq!(visible, on_disk);
        assert_eq!(baseline, on_disk);
        let merged = merge_tracked_games(&baseline, visible, &on_disk);
        assert_eq!(merged, on_disk);
    }

    #[test]
    fn an_unreadable_pick_next_to_a_readable_one_still_re_adds_the_changed_removed_game() {
        let mut baseline = vec![game("a.exe"), game("b.exe")];
        let mut visible = vec![game("a.exe")];
        let mut retracked_b = game("b.exe");
        retracked_b.auto_apply = !retracked_b.auto_apply;
        let on_disk = vec![game("a.exe"), retracked_b, game("c.exe")];

        adopt_games_added_on_disk(
            &mut baseline,
            &mut visible,
            &on_disk,
            &[PathBuf::from("c.exe")],
            true,
        );

        // `c` is new on disk so it is appended first; `b` is re-added after.
        assert_eq!(
            visible,
            vec![on_disk[0].clone(), on_disk[2].clone(), on_disk[1].clone()]
        );
        assert!(on_disk.iter().all(|g| baseline.contains(g)));
    }

    #[test]
    fn picking_a_game_already_shown_keeps_the_users_edits_to_it() {
        let mut edited_a = game("a.exe");
        edited_a.auto_apply = !edited_a.auto_apply;
        let mut baseline = vec![game("a.exe")];
        let mut visible = vec![edited_a.clone()];

        adopt_games_added_on_disk(
            &mut baseline,
            &mut visible,
            &[game("a.exe")],
            &[PathBuf::from("a.exe")],
            false,
        );

        assert_eq!(visible, vec![edited_a]);
    }

    #[test]
    fn an_apply_after_a_refresh_neither_duplicates_nor_drops_the_new_game() {
        let mut baseline = vec![game("a.exe")];
        let mut visible = vec![game("a.exe")];
        let on_disk = vec![game("a.exe"), game("b.exe")];
        adopt_games_added_on_disk(&mut baseline, &mut visible, &on_disk, &[], false);
        let mut edited_a = visible[0].clone();
        edited_a.game_cursor = !edited_a.game_cursor;
        visible[0] = edited_a.clone();

        let merged = merge_tracked_games(&baseline, visible, &on_disk);

        assert_eq!(merged, vec![edited_a, game("b.exe")]);
    }

    #[test]
    fn merge_tracked_games_keeps_a_game_the_user_removed_in_settings_removed() {
        let opened = vec![game("a.exe"), game("b.exe")];
        let edited = vec![game("a.exe")];
        let on_disk = opened.clone();

        let merged = merge_tracked_games(&opened, edited, &on_disk);

        assert_eq!(merged, vec![game("a.exe")]);
    }

    #[test]
    fn merge_tracked_games_keeps_the_users_edits_to_a_game_and_adds_no_duplicate() {
        let opened = vec![game("a.exe")];
        let mut edited_a = game("a.exe");
        edited_a.auto_apply = !edited_a.auto_apply;
        let on_disk = vec![game("a.exe"), game("b.exe")];

        let merged = merge_tracked_games(&opened, vec![edited_a.clone()], &on_disk);

        assert_eq!(merged, vec![edited_a, game("b.exe")]);
    }

    #[test]
    fn merge_tracked_games_does_not_duplicate_a_game_already_in_the_edited_list() {
        let merged = merge_tracked_games(&[], vec![game("b.exe")], &[game("b.exe")]);

        assert_eq!(merged, vec![game("b.exe")]);
    }

    #[test]
    fn save_keeps_a_cursor_toggle_the_tray_persisted_but_settings_has_not_heard_of() {
        // Opened with the cursor off; the hotkey turned it on, the message to
        // Settings was still in flight at Save: the checkbox shows "off" still.
        assert!(merge_cursor_enabled(false, false, true));
        // The user ticked the box themselves: that wins over the disk.
        assert!(merge_cursor_enabled(false, true, false));
        assert!(!merge_cursor_enabled(true, false, true));
        // Nothing happened anywhere.
        assert!(!merge_cursor_enabled(false, false, false));
    }

    #[test]
    fn save_keeps_disk_games_and_cursor_toggle_while_writing_the_users_edit() {
        let opened = Config::default();
        let edited = Config {
            log_ui_hangs: !opened.log_ui_hangs,
            ..Config::default()
        };

        let mut on_disk = Config::default();
        on_disk.cursor.enabled = true;
        on_disk.tracked_games = vec![game("b.exe")];

        apply_saved_changes(&opened, edited, false, &mut on_disk);

        assert_eq!(
            on_disk.log_ui_hangs, !opened.log_ui_hangs,
            "the user's edit is saved"
        );
        assert!(on_disk.cursor.enabled, "the tray's toggle survives");
        assert_eq!(on_disk.tracked_games, vec![game("b.exe")]);
    }

    #[test]
    fn save_leaves_fields_the_user_did_not_change_as_they_are_on_disk() {
        let opened = Config::default();
        let edited = opened.clone();

        // Everything differs on disk: changed by the tray/hotkeys meanwhile.
        let mut on_disk = Config {
            hide_taskbar_on_apply: !opened.hide_taskbar_on_apply,
            update_mode: UpdateMode::Ask,
            log_ui_hangs: !opened.log_ui_hangs,
            taskbar_hide_mode: TaskbarHideMode::HoverReveal,
            ..Config::default()
        };
        on_disk.hotkeys.toggle_borderless = Some("Ctrl+F1".to_string());
        on_disk.cursor.size += 5;
        on_disk.tracked_games = vec![game("b.exe")];
        let expected = on_disk.clone();

        apply_saved_changes(&opened, edited, false, &mut on_disk);

        assert_eq!(on_disk, expected);
    }

    #[test]
    fn save_never_writes_the_zone_the_editor_already_persisted() {
        let opened = Config::default();
        let mut edited = opened.clone();
        let zone = |width| {
            Some(Zone {
                x: 0,
                y: 0,
                width,
                height: 100,
            })
        };
        edited.zone = zone(10);
        edited.log_ui_hangs = !opened.log_ui_hangs;

        let mut on_disk = opened.clone();
        on_disk.zone = zone(20);
        let disk_zone = on_disk.zone;

        apply_saved_changes(&opened, edited, false, &mut on_disk);

        assert_eq!(on_disk.zone, disk_zone);
        assert_eq!(on_disk.log_ui_hangs, !opened.log_ui_hangs);
    }

    #[test]
    fn save_writes_a_changed_field_and_keeps_an_untouched_one_from_disk() {
        let opened = Config::default();
        let mut edited = opened.clone();
        edited.hotkeys.toggle_taskbar_autohide = Some("Ctrl+F2".to_string());
        edited.cursor.size += 3;

        let mut on_disk = opened.clone();
        on_disk.hotkeys.toggle_borderless = Some("Ctrl+F1".to_string());
        on_disk.cursor.enabled = true;

        apply_saved_changes(&opened, edited.clone(), false, &mut on_disk);

        assert_eq!(
            on_disk.hotkeys.toggle_taskbar_autohide,
            Some("Ctrl+F2".to_string())
        );
        assert_eq!(
            on_disk.hotkeys.toggle_borderless,
            Some("Ctrl+F1".to_string())
        );
        assert_eq!(on_disk.cursor.size, edited.cursor.size);
        assert!(
            on_disk.cursor.enabled,
            "the hotkey's toggle survives a cursor edit"
        );
    }

    #[test]
    fn save_does_not_overwrite_a_cursor_toggle_landing_between_the_last_tick_and_the_write() {
        // Issue #215: the checkbox still shows what Settings saw (off); the
        // hotkey turned the cursor on just before Save took the lock.
        let opened = Config::default();
        let edited = opened.clone();
        let mut on_disk = opened.clone();
        on_disk.cursor.enabled = true;

        apply_saved_changes(&opened, edited, opened.cursor.enabled, &mut on_disk);

        assert!(on_disk.cursor.enabled);
    }

    #[test]
    fn a_cursor_toggle_adopted_from_the_tray_is_the_new_baseline() {
        let mut state = SettingsState::from_config(&Config::default());
        state.apply_external_cursor_enabled(true);
        let edits = take_edits(&mut state, &mut |_| None);
        assert!(edits.cursor_seen && edits.config.cursor.enabled);
    }

    #[test]
    fn save_adopts_a_cursor_toggle_reported_by_the_final_tick() {
        let mut state = SettingsState::from_config(&Config::default());
        assert!(!state.cursor.enabled);

        let mut contexts = Vec::new();
        let mut on_tick = |context| {
            contexts.push(context);
            Some(true)
        };
        let edits = take_edits(&mut state, &mut on_tick);
        assert!(edits.config.cursor.enabled);
        assert_eq!(contexts.len(), 1);
    }

    #[test]
    fn save_keeps_the_checkbox_when_the_final_tick_reports_nothing() {
        let mut state = SettingsState::from_config(&Config::default());
        state.cursor.enabled = true;
        let edits = take_edits(&mut state, &mut |_| None);
        assert!(edits.config.cursor.enabled);
    }

    /// A temp config dir holding `config`, and Settings opened on it.
    fn open(config: &Config) -> (tempfile::TempDir, Baseline, SettingsState) {
        let tmp = tempfile::tempdir().unwrap();
        profile_store::save(tmp.path(), config).unwrap();
        let baseline = Baseline {
            config: config.clone(),
            start_with_windows: false,
        };
        (tmp, baseline, SettingsState::from_config(config))
    }

    fn apply(
        dir: &Path,
        baseline: &mut Baseline,
        state: &mut SettingsState,
    ) -> Result<(), SettingsUiError> {
        apply_settings(dir, baseline, state, &mut |_| None, &mut |_| Ok(()))
    }

    fn editor_result() -> ZoneEditorResult {
        ZoneEditorResult {
            zone: Zone {
                x: 1,
                y: 2,
                width: 640,
                height: 480,
            },
            hide_taskbar_on_apply: true,
        }
    }

    #[test]
    fn an_editor_save_after_apply_is_not_an_unapplied_edit() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.log_ui_hangs = !state.log_ui_hangs;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();
        assert!(!baseline.differs_from(&state));

        adopt_editor_save(&mut state, &mut baseline, editor_result());

        assert!(!baseline.differs_from(&state));
    }

    #[test]
    fn an_editor_save_plus_another_edit_is_still_an_unapplied_edit() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.log_ui_hangs = !state.log_ui_hangs;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();

        adopt_editor_save(&mut state, &mut baseline, editor_result());
        state.log_ui_hangs = !state.log_ui_hangs;

        assert!(baseline.differs_from(&state));
    }

    #[test]
    fn apply_persists_the_edit_and_moves_the_baseline_to_what_was_applied() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.log_ui_hangs = !state.log_ui_hangs;

        apply(tmp.path(), &mut baseline, &mut state).unwrap();

        let on_disk = profile_store::load(tmp.path()).unwrap();
        assert_eq!(on_disk.log_ui_hangs, state.log_ui_hangs);
        assert_eq!(baseline.config, state.to_config());
    }

    #[test]
    fn close_after_apply_leaves_the_disk_at_the_applied_state_without_later_edits() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.log_ui_hangs = !state.log_ui_hangs;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();
        let applied = state.to_config();

        // An edit after the Apply, then Close: Close never writes, so what
        // Settings shows when reopened is exactly the applied state.
        state.cursor.size += 4;

        let reopened = profile_store::load(tmp.path()).unwrap();
        assert_eq!(reopened, applied);
        assert_ne!(reopened, state.to_config());
    }

    #[test]
    fn save_and_exit_after_apply_writes_only_what_changed_since_and_keeps_new_disk_games() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.log_ui_hangs = !state.log_ui_hangs;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();

        // The tray changes a field Settings never touched and adds a game,
        // then the user edits another field.
        profile_store::update(tmp.path(), |config| {
            config.hide_taskbar_on_apply = !config.hide_taskbar_on_apply;
            config.log_ui_hangs = !config.log_ui_hangs;
            config.tracked_games = vec![game("b.exe")];
        })
        .unwrap();
        let tray_log_ui_hangs = profile_store::load(tmp.path()).unwrap().log_ui_hangs;
        state.cursor.size += 4;

        apply(tmp.path(), &mut baseline, &mut state).unwrap();

        let on_disk = profile_store::load(tmp.path()).unwrap();
        assert_eq!(on_disk.cursor.size, state.cursor.size, "the new edit");
        assert_eq!(
            on_disk.log_ui_hangs, tray_log_ui_hangs,
            "not re-written from the already applied edit"
        );
        assert_eq!(on_disk.tracked_games, vec![game("b.exe")]);
    }

    #[test]
    fn a_cursor_checkbox_ticked_then_unticked_across_two_applies_ends_up_off_on_disk() {
        let (tmp, mut baseline, mut state) = open(&Config::default());

        state.cursor.enabled = true;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();
        assert!(profile_store::load(tmp.path()).unwrap().cursor.enabled);

        state.cursor.enabled = false;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();
        assert!(!profile_store::load(tmp.path()).unwrap().cursor.enabled);
    }

    #[test]
    fn apply_touches_autostart_only_when_the_checkbox_changed_since_the_last_apply() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        let mut calls = Vec::new();
        let mut set = |enabled| {
            calls.push(enabled);
            Ok(())
        };

        apply_settings(
            tmp.path(),
            &mut baseline,
            &mut state,
            &mut |_| None,
            &mut set,
        )
        .unwrap();
        state.start_with_windows = true;
        apply_settings(
            tmp.path(),
            &mut baseline,
            &mut state,
            &mut |_| None,
            &mut set,
        )
        .unwrap();
        apply_settings(
            tmp.path(),
            &mut baseline,
            &mut state,
            &mut |_| None,
            &mut set,
        )
        .unwrap();

        assert_eq!(calls, vec![true]);
        assert!(baseline.start_with_windows);
    }

    #[test]
    fn a_failed_config_write_leaves_the_baseline_unchanged() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        let before = baseline.config.clone();
        let seen = state.cursor_enabled_seen;
        state.cursor.enabled = !state.cursor.enabled;
        state.start_with_windows = true;
        // A config dir that is really a file, so the write cannot succeed: on
        // Windows (the target OS) creating the lock file or config inside a
        // path that is a regular file fails with NotADirectory/access errors.
        let not_a_dir = tmp.path().join("file");
        std::fs::write(&not_a_dir, b"x").unwrap();
        let mut autostart_calls = 0;

        let result = apply_settings(
            &not_a_dir,
            &mut baseline,
            &mut state,
            &mut |_| None,
            &mut |_| {
                autostart_calls += 1;
                Ok(())
            },
        );

        assert!(matches!(result, Err(SettingsUiError::Config(_))));
        assert_eq!(baseline.config, before);
        assert!(!baseline.start_with_windows);
        assert_eq!(state.cursor_enabled_seen, seen);
        assert_eq!(autostart_calls, 0);
    }

    fn failing_autostart(
        dir: &Path,
        baseline: &mut Baseline,
        state: &mut SettingsState,
    ) -> Result<(), SettingsUiError> {
        apply_settings(dir, baseline, state, &mut |_| None, &mut |_| {
            Err(AutostartError::CurrentExe(std::io::Error::other("exe")))
        })
    }

    #[test]
    fn a_failed_autostart_write_still_advances_the_config_baseline() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.cursor.enabled = true;
        state.log_ui_hangs = !state.log_ui_hangs;
        state.start_with_windows = true;

        let result = failing_autostart(tmp.path(), &mut baseline, &mut state);

        assert!(matches!(result, Err(SettingsUiError::Autostart(_))));
        assert_eq!(baseline.config, state.to_config());
        assert!(state.cursor_enabled_seen);
        assert!(!baseline.start_with_windows);
        assert_eq!(profile_store::load(tmp.path()).unwrap(), baseline.config);
    }

    #[test]
    fn unticking_the_cursor_after_a_partial_apply_reaches_the_disk() {
        let (tmp, mut baseline, mut state) = open(&Config::default());
        state.cursor.enabled = true;
        state.start_with_windows = true;
        failing_autostart(tmp.path(), &mut baseline, &mut state).unwrap_err();

        state.cursor.enabled = false;
        apply(tmp.path(), &mut baseline, &mut state).unwrap();

        assert!(!profile_store::load(tmp.path()).unwrap().cursor.enabled);
    }

    #[test]
    fn an_outside_cursor_toggle_updates_the_checkbox_and_save_writes_it() {
        let mut state = SettingsState::from_config(&Config::default());
        assert!(!state.cursor.enabled);

        // The game-cursor hotkey turns it on while Settings is open.
        state.apply_external_cursor_enabled(true);
        assert!(state.cursor.enabled);
        assert!(state.to_config().cursor.enabled);

        // The user then unticks the checkbox; a later outside toggle wins again.
        state.cursor.enabled = false;
        state.apply_external_cursor_enabled(true);
        assert!(state.to_config().cursor.enabled);
    }

    #[test]
    fn an_outside_cursor_toggle_leaves_other_unsaved_edits_alone() {
        let mut state = SettingsState::from_config(&Config::default());
        state.cursor.size += 10;
        let size = state.cursor.size;

        state.apply_external_cursor_enabled(true);

        assert_eq!(state.cursor.size, size);
    }

    #[test]
    fn a_declined_live_reapply_stays_off_the_status_line() {
        let declined = placement::Outcome::Declined(placement::Declined::NoZone);

        assert_eq!(live_apply_status("Thing", &declined), None);
    }

    #[test]
    fn a_hung_game_gets_the_not_responding_message_not_the_generic_one() {
        use crate::win32::Win32Error;
        let hung = placement::Outcome::Failed(Win32Error::WindowHung);
        let other = placement::Outcome::Failed(Win32Error::WindowMinimized);

        let hung_message = live_apply_status("Thing", &hung).unwrap();

        assert!(hung_message.contains("Thing is not responding"));
        assert_eq!(
            live_apply_status("Thing", &other),
            Some(live_apply_failure_message("Thing"))
        );
        assert_eq!(
            live_apply_status("Thing", &placement::Outcome::Applied),
            None
        );
    }

    #[test]
    fn live_apply_failure_message_names_the_game_and_explains_the_fallback() {
        let message = live_apply_failure_message("Thing");

        assert_eq!(
            message,
            "couldn't reposition Thing live -- the saved Zone will be used the next time it launches or you apply it"
        );
    }

    #[test]
    fn config_with_zone_replaces_only_the_zone_of_the_on_disk_config() {
        let mut on_disk = Config {
            zone: Some(Zone {
                x: 1,
                y: 2,
                width: 3,
                height: 4,
            }),
            ..Config::default()
        };
        on_disk.hotkeys.toggle_borderless = Some("Ctrl+B".to_string());
        let new_zone = Zone {
            x: 100,
            y: 50,
            width: 800,
            height: 600,
        };

        let updated = config_with_zone(on_disk.clone(), Some(new_zone));

        assert_eq!(updated.zone, Some(new_zone));
        assert_eq!(updated.hotkeys, on_disk.hotkeys);
        assert_eq!(updated.tracked_games, on_disk.tracked_games);
        assert_eq!(config_with_zone(on_disk, None).zone, None);
    }

    #[test]
    fn persist_zone_writes_the_zone_and_keeps_the_rest_of_the_on_disk_config() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let config = Config {
            hotkeys: HotkeyBindings {
                toggle_borderless: Some("Ctrl+B".to_string()),
                ..HotkeyBindings::default()
            },
            hide_taskbar_on_apply: false,
            ..Config::default()
        };
        profile_store::save(dir, &config).unwrap();
        let zone = Zone {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        };

        let saved = persist_zone(dir, Some(zone)).unwrap();

        let reloaded = profile_store::load(dir).unwrap();
        assert_eq!(reloaded.zone, Some(zone));
        assert_eq!(reloaded.hotkeys, config.hotkeys);
        assert_eq!(
            saved, reloaded,
            "persist_zone must return the on-disk config the live re-apply reads"
        );
        assert!(!saved.hide_taskbar_on_apply);
    }

    #[test]
    fn persist_editor_result_writes_the_zone_and_the_flag_together() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let config = Config {
            hotkeys: HotkeyBindings {
                toggle_borderless: Some("Ctrl+B".to_string()),
                ..HotkeyBindings::default()
            },
            hide_taskbar_on_apply: false,
            ..Config::default()
        };
        profile_store::save(dir, &config).unwrap();
        let zone = Zone {
            x: 10,
            y: 20,
            width: 300,
            height: 200,
        };

        let saved = persist_editor_result(
            dir,
            ZoneEditorResult {
                zone,
                hide_taskbar_on_apply: true,
            },
        )
        .unwrap();

        let reloaded = profile_store::load(dir).unwrap();
        assert_eq!(reloaded.zone, Some(zone));
        assert!(reloaded.hide_taskbar_on_apply);
        assert_eq!(reloaded.hotkeys, config.hotkeys);
        assert_eq!(saved, reloaded);
    }

    #[test]
    fn persist_editor_result_can_turn_the_flag_off() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        profile_store::save(
            dir,
            &Config {
                hide_taskbar_on_apply: true,
                ..Config::default()
            },
        )
        .unwrap();
        let zone = Zone {
            x: 0,
            y: 0,
            width: 100,
            height: 100,
        };

        persist_editor_result(
            dir,
            ZoneEditorResult {
                zone,
                hide_taskbar_on_apply: false,
            },
        )
        .unwrap();

        assert!(!profile_store::load(dir).unwrap().hide_taskbar_on_apply);
    }

    #[test]
    fn a_cancelled_editor_writes_nothing() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        let config = Config {
            hide_taskbar_on_apply: true,
            ..Config::default()
        };
        profile_store::save(dir, &config).unwrap();
        let path = dir.join(profile_store::CONFIG_FILE_NAME);
        let before = std::fs::read(&path).unwrap();

        // What `run_zone_editor_overlay` returns for Cancel or a window close.
        assert_eq!(persist_editor_outcome(dir, None).unwrap(), None);

        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn a_saved_editor_outcome_is_written_and_handed_back() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path();
        profile_store::save(dir, &Config::default()).unwrap();
        let result = ZoneEditorResult {
            zone: Zone {
                x: 5,
                y: 6,
                width: 700,
                height: 400,
            },
            hide_taskbar_on_apply: true,
        };

        assert_eq!(
            persist_editor_outcome(dir, Some(result)).unwrap(),
            Some(result)
        );

        let reloaded = profile_store::load(dir).unwrap();
        assert_eq!(reloaded.zone, Some(result.zone));
        assert!(reloaded.hide_taskbar_on_apply);
    }
}
