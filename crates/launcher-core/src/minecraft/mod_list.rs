//! The mods a loader will read from an instance's `minecraft/mods` folder, for the
//! session log. Names only: nothing is opened or hashed, and the folder is resolved
//! through no-follow directory handles like the screenshot gallery, so a redirected
//! `minecraft` or `mods` folder is reported as unreadable instead of listed.
use std::{
    collections::{HashMap, HashSet},
    hash::{Hash, Hasher},
    sync::Mutex,
};

use uuid::Uuid;

use crate::{
    error::CoreError, modpack::state::PackState, paths::AppPaths, session_log::Level,
    storage::map_private_error,
};

/// Directory entries examined, so a huge folder cannot stall a launch.
const MAX_SCANNED: usize = 5_000;
/// Names written in full; a larger folder is counted but not listed.
const MAX_NAMES: usize = 600;
const NAME_CHARS: usize = 96;
/// Below the 1 KiB the session log keeps of one note.
const LINE_BYTES: usize = 800;

#[derive(Debug, Default, PartialEq, Eq)]
pub struct ModReport {
    /// Jar files in the folder, sorted: what a loader reads at startup.
    pub loaded: Vec<String>,
    /// Jar files the installation did not place there.
    pub player_added: Vec<String>,
    /// Files switched off by a `.disabled` suffix, which loaders skip.
    pub disabled: usize,
    /// Mods the installation records but the folder no longer holds.
    pub missing: Vec<String>,
    /// More entries existed than were examined or listed.
    pub truncated: bool,
}

/// A file name that cannot break a log line, bounded in length.
fn clean(name: &str) -> String {
    name.chars()
        .map(|ch| if ch.is_control() { '?' } else { ch })
        .take(NAME_CHARS)
        .collect()
}

fn is_jar(name: &str) -> bool {
    name.rsplit_once('.')
        .is_some_and(|(stem, extension)| !stem.is_empty() && extension.eq_ignore_ascii_case("jar"))
}

/// Mod file names the installation recorded under `mods/`, lowercase.
pub fn managed_names(pack: &PackState) -> HashSet<String> {
    pack.files
        .iter()
        .filter_map(|file| file.path.strip_prefix("mods/"))
        .filter(|name| !name.contains('/'))
        .map(str::to_ascii_lowercase)
        .collect()
}

fn build(names: impl IntoIterator<Item = String>, managed: &HashSet<String>) -> ModReport {
    let mut report = ModReport::default();
    let mut present = HashSet::new();
    for name in names {
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".disabled") {
            report.disabled += 1;
        } else if is_jar(&name) {
            if !managed.contains(&lower) {
                report.player_added.push(clean(&name));
            }
            present.insert(lower);
            report.loaded.push(clean(&name));
        }
    }
    report.loaded.sort_unstable();
    report.player_added.sort_unstable();
    report.missing = managed
        .iter()
        .filter(|name| is_jar(name) && !present.contains(*name))
        .map(|name| clean(name))
        .collect();
    report.missing.sort_unstable();
    if report.loaded.len() > MAX_NAMES {
        report.truncated = true;
        report.loaded.truncate(MAX_NAMES);
    }
    report
}

/// Read the folder's names. A missing folder is an empty report; a redirected one
/// is refused.
pub fn scan(
    paths: &AppPaths,
    instance: Uuid,
    managed: &HashSet<String>,
) -> Result<ModReport, CoreError> {
    let root = paths.instance(instance)?;
    let private = private_fs::PrivateDir::open(&root).map_err(map_private_error)?;
    let instance_directory = super::world_backup::capability(&private)?;
    let folder = super::screenshots::child_directory(&instance_directory, "minecraft")?
        .map(|game| super::screenshots::child_directory(&game, "mods"))
        .transpose()?
        .flatten();
    let Some(folder) = folder else {
        return Ok(build([], managed));
    };
    let mut names = Vec::new();
    let mut scanned = 0_usize;
    let mut cut = false;
    for entry in folder.entries().map_err(crate::storage::map_io_error)? {
        scanned += 1;
        if scanned > MAX_SCANNED {
            cut = true;
            break;
        }
        let Ok(name) = entry
            .map_err(crate::storage::map_io_error)?
            .file_name()
            .into_string()
        else {
            continue;
        };
        // Subfolders are not scanned by the loaders this launcher installs.
        if folder
            .symlink_metadata(&name)
            .is_ok_and(|metadata| metadata.is_dir())
        {
            continue;
        }
        names.push(name);
    }
    let mut report = build(names, managed);
    report.truncated |= cut;
    Ok(report)
}

/// Session-log lines for a report: one summary, then the player's own mods, the
/// mods that vanished, and the full list in chunks.
pub fn lines(report: &ModReport, with_list: bool) -> Vec<String> {
    let mut lines = vec![format!(
        "mods loaded={}{} player_added={} disabled={} missing={}",
        report.loaded.len(),
        if report.truncated { "+" } else { "" },
        report.player_added.len(),
        report.disabled,
        report.missing.len()
    )];
    let mut push_names = |label: &str, names: &[String]| {
        let mut current = String::new();
        let mut part = 1;
        for name in names {
            if !current.is_empty() && current.len() + name.len() + 2 > LINE_BYTES {
                lines.push(format!("mods {label} part={part}: {current}"));
                current.clear();
                part += 1;
            }
            if !current.is_empty() {
                current.push_str(", ");
            }
            current.push_str(name);
        }
        if !current.is_empty() {
            let suffix = if part > 1 {
                format!(" part={part}")
            } else {
                String::new()
            };
            lines.push(format!("mods {label}{suffix}: {current}"));
        }
    };
    push_names("player_added", &report.player_added);
    push_names("missing", &report.missing);
    if with_list {
        push_names("list", &report.loaded);
    }
    lines
}

fn fingerprint(report: &ModReport) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    report.loaded.hash(&mut hasher);
    report.missing.hash(&mut hasher);
    hasher.finish()
}

static LISTED: Mutex<Option<HashMap<Uuid, u64>>> = Mutex::new(None);

/// Whether this process already wrote the same list for the instance; remembers it.
fn already_listed(instance: Uuid, report: &ModReport) -> bool {
    let Ok(mut listed) = LISTED.lock() else {
        return false;
    };
    let print = fingerprint(report);
    listed
        .get_or_insert_with(HashMap::new)
        .insert(instance, print)
        == Some(print)
}

/// Write the instance's mods to the session log when Play checks it. The full list
/// appears once per process unless it changes; every launch gets the summary. A
/// listing failure is noted and never blocks the launch.
pub fn log_for_play(paths: &AppPaths, instance: Uuid, pack: &PackState) {
    match scan(paths, instance, &managed_names(pack)) {
        Ok(report) => {
            let with_list = !already_listed(instance, &report);
            for line in lines(&report, with_list) {
                crate::network_log::note(Level::Info, &line);
            }
        }
        Err(error) => crate::network_log::note(
            Level::Warn,
            &format!(
                "mods listing failed error={}",
                serde_json::to_value(error.code())
                    .ok()
                    .and_then(|value| value.as_str().map(str::to_owned))
                    .unwrap_or_else(|| "unknown".to_owned())
            ),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn managed(names: &[&str]) -> HashSet<String> {
        names.iter().map(|name| name.to_ascii_lowercase()).collect()
    }

    fn names(list: &[&str]) -> Vec<String> {
        list.iter().map(|name| (*name).to_owned()).collect()
    }

    #[test]
    fn only_jar_files_load_and_disabled_ones_are_counted() {
        let report = build(
            names(&[
                "b.jar",
                "A.JAR",
                "c.jar.disabled",
                "notes.txt",
                ".jar",
                "d.zip",
            ]),
            &managed(&[]),
        );
        assert_eq!(report.loaded, ["A.JAR", "b.jar"]);
        assert_eq!(report.disabled, 1);
    }

    #[test]
    fn mods_the_installation_did_not_place_are_the_players() {
        let report = build(
            names(&["pack.jar", "Mine.jar"]),
            &managed(&["pack.jar", "gone.jar"]),
        );
        assert_eq!(report.player_added, ["Mine.jar"]);
        assert_eq!(report.missing, ["gone.jar"]);
    }

    #[test]
    fn names_never_break_a_log_line() {
        let report = build(
            names(&["a\nb.jar", &format!("{}.jar", "x".repeat(300))]),
            &managed(&[]),
        );
        assert!(report.loaded.iter().all(|name| !name.contains('\n')));
        assert!(
            report
                .loaded
                .iter()
                .all(|name| name.chars().count() <= NAME_CHARS)
        );
    }

    #[test]
    fn a_large_folder_is_counted_but_listed_only_up_to_the_bound() {
        let many: Vec<String> = (0..MAX_NAMES + 5).map(|n| format!("m{n:04}.jar")).collect();
        let report = build(many, &managed(&[]));
        assert_eq!(report.loaded.len(), MAX_NAMES);
        assert!(report.truncated);
    }

    #[test]
    fn long_lists_are_split_below_the_note_limit() {
        let many: Vec<String> = (0..120)
            .map(|n| format!("some-long-mod-name-{n:03}.jar"))
            .collect();
        let report = build(many, &managed(&[]));
        let lines = lines(&report, true);
        assert!(lines[0].starts_with("mods loaded=120 player_added=120"));
        assert!(lines.len() > 3);
        assert!(lines.iter().all(|line| line.len() <= 900));
        assert!(
            lines
                .iter()
                .any(|line| line.starts_with("mods list part=2"))
        );
        assert!(super::lines(&report, false).len() < lines.len());
    }

    #[test]
    fn the_same_list_is_written_once_per_process() {
        let instance = Uuid::new_v4();
        let report = build(names(&["a.jar"]), &managed(&[]));
        assert!(!already_listed(instance, &report));
        assert!(already_listed(instance, &report));
        let changed = build(names(&["a.jar", "b.jar"]), &managed(&[]));
        assert!(!already_listed(instance, &changed));
    }

    #[test]
    fn the_folder_is_read_by_name_and_a_missing_one_is_empty() {
        let (paths, id) = super::super::play::tests::registered_instance();
        let game = paths.game_directory(id).unwrap_or_else(|_| panic!("game"));
        let empty = scan(&paths, id, &managed(&["pack.jar"])).unwrap_or_else(|_| panic!("scan"));
        assert!(empty.loaded.is_empty());
        assert_eq!(empty.missing, ["pack.jar"]);
        let folder = game.join("mods");
        std::fs::create_dir_all(folder.join("nested")).unwrap_or_else(|_| panic!("dir"));
        for name in ["pack.jar", "mine.jar", "old.jar.disabled", "readme.txt"] {
            std::fs::write(folder.join(name), b"x").unwrap_or_else(|_| panic!("file"));
        }
        let report = scan(&paths, id, &managed(&["pack.jar"])).unwrap_or_else(|_| panic!("scan"));
        assert_eq!(report.loaded, ["mine.jar", "pack.jar"]);
        assert_eq!(report.player_added, ["mine.jar"]);
        assert_eq!(report.disabled, 1);
        assert!(report.missing.is_empty());
        std::fs::remove_dir_all(paths.root()).unwrap_or_else(|_| panic!("cleanup"));
    }
}
