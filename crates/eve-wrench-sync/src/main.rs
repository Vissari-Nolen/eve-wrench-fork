//! `eve-wrench-sync`: keeps every EVE account and character in step with a
//! main account and main character, automatically. It runs in the
//! background, waits for every EVE client to close, then copies the chosen
//! setting groups and backs up each file it changes. Settings live in EVE
//! Wrench's own settings.json, so the app and this tool share one config.

use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use eve_wrench_core::autosync::{self, AutoSyncConfig, ClientProbe as _, SystemProbe, startup};
use eve_wrench_core::config::Config;
use eve_wrench_core::copy::COPY_GROUPS;
use eve_wrench_core::{Locations, SettingsKind, esi, scan};

const USAGE: &str = "\
eve-wrench-sync: sync EVE settings from your main to every other account and
character, automatically, whenever all EVE clients are closed.

Quick start:
  eve-wrench-sync list                     find your main's ids
  eve-wrench-sync main-account <id>
  eve-wrench-sync main-character <id>
  eve-wrench-sync enable
  eve-wrench-sync startup on               run in the background at sign-in

Running:
  watch [--hidden]      watch for clients closing and sync (the default)
  now                   sync once right now (every client must be closed)
  status                show settings, what a sync would write, and the last run
  list                  list accounts and characters with their ids
  undo                  put back every file the last sync changed
  restore <id>          put back the newest automatic backup of an account or character

Choosing what syncs:
  enable | disable
  main-account <id>     account whose overview, audio, camera, dialogs... are copied
  main-character <id>   character whose windows, Neocom, chat, info panels are copied
  source-profile <name|any>     settings profile the main is read from
  profiles <name>... | profiles all     profiles that receive the sync
  exclude <id>...       never sync to these accounts or characters
  include <id>...       undo exclude
  only <id>... | only all       sync only to these ids
  groups                list setting groups and which are on
  groups account <group>... | groups account default
  groups character <group>... | groups character default
  client-prefs on|off   also copy prefs.ini (graphics, window mode) between profiles
  settle <seconds>      wait after the last client closes (default 15)
  keep-backups <n>      automatic backups kept per file (default 10)
  startup on|off        start the watcher at Windows sign-in
";

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let data_dir = Locations::default_data_dir();
    let result = run_command(&data_dir, &args);
    if let Err(error) = result {
        eprintln!("Error: {error}");
        std::process::exit(1);
    }
}

fn run_command(data_dir: &Path, args: &[String]) -> Result<(), String> {
    let command = args.first().map(String::as_str).unwrap_or("watch");
    let rest = args.get(1..).unwrap_or_default();
    match command {
        "watch" => watch(data_dir, rest.iter().any(|a| a == "--hidden")),
        "now" => now(data_dir),
        "status" => status(data_dir),
        "list" => list(data_dir),
        "undo" => undo(data_dir),
        "restore" => restore(data_dir, one_arg(rest, "restore <id>")?),
        "groups" if rest.is_empty() => {
            print_groups(&load(data_dir).auto_sync);
            Ok(())
        }
        "startup" => set_startup(on_off(rest)?),
        "help" | "--help" | "-h" => {
            print!("{USAGE}");
            Ok(())
        }
        _ => edit(data_dir, |sync| apply_setting(sync, command, rest)),
    }
}

fn one_arg<'a>(rest: &'a [String], usage: &str) -> Result<&'a str, String> {
    match rest {
        [one] => Ok(one),
        _ => Err(format!("usage: {usage}")),
    }
}

fn on_off(rest: &[String]) -> Result<bool, String> {
    match rest.first().map(String::as_str) {
        Some("on") => Ok(true),
        Some("off") => Ok(false),
        _ => Err("expected on or off".into()),
    }
}

fn ids(rest: &[String], usage: &str) -> Result<Vec<String>, String> {
    if rest.is_empty() {
        return Err(format!("usage: {usage}"));
    }
    for id in rest {
        if id.parse::<u64>().is_err() {
            return Err(format!("{id} is not an account or character id"));
        }
    }
    Ok(rest.to_vec())
}

fn known_group(kind: SettingsKind, id: &str) -> bool {
    COPY_GROUPS.iter().any(|g| g.id == id && g.applies_to(kind))
}

// Every setting change goes through here, so `run_command` can save once.
fn apply_setting(
    sync: &mut AutoSyncConfig,
    command: &str,
    rest: &[String],
) -> Result<String, String> {
    Ok(match command {
        "enable" => {
            sync.enabled = true;
            "Auto sync is on".into()
        }
        "disable" => {
            sync.enabled = false;
            "Auto sync is off".into()
        }
        "main-account" => {
            let id = ids(rest, "main-account <id>")?;
            sync.set_source(SettingsKind::User, &id[0], None);
            format!("Main account is {}", id[0])
        }
        "main-character" => {
            let id = ids(rest, "main-character <id>")?;
            sync.set_source(SettingsKind::Char, &id[0], None);
            format!("Main character is {}", id[0])
        }
        "source-profile" => {
            let name = one_arg(rest, "source-profile <name|any>")?;
            sync.source_profile = (name != "any").then(|| name.to_string());
            format!("Main is read from {}", name)
        }
        "profiles" => {
            if rest.is_empty() {
                return Err("usage: profiles <name>... | profiles all".into());
            }
            sync.target_profiles = if rest == ["all"] {
                vec![]
            } else {
                rest.to_vec()
            };
            "Target profiles updated".into()
        }
        "exclude" => {
            for id in ids(rest, "exclude <id>...")? {
                sync.set_excluded(&id, true);
            }
            "Excluded".into()
        }
        "include" => {
            for id in ids(rest, "include <id>...")? {
                sync.set_excluded(&id, false);
            }
            "Included".into()
        }
        "only" => {
            sync.only_targets = if rest == ["all"] {
                vec![]
            } else {
                ids(rest, "only <id>... | only all")?
            };
            "Targets updated".into()
        }
        "groups" => {
            let (kind, label) = match rest.first().map(String::as_str) {
                Some("account") => (SettingsKind::User, "account"),
                Some("character") => (SettingsKind::Char, "character"),
                _ => return Err("usage: groups account|character <group>... | default".into()),
            };
            let chosen = &rest[1..];
            let value = if chosen == ["default"] {
                None
            } else {
                if let Some(bad) = chosen.iter().find(|g| !known_group(kind, g)) {
                    return Err(format!(
                        "{bad} is not a {label} group; run `groups` to see them"
                    ));
                }
                Some(chosen.to_vec())
            };
            match kind {
                SettingsKind::User => sync.account_groups = value,
                SettingsKind::Char => sync.character_groups = value,
            }
            format!("{label} groups updated")
        }
        "client-prefs" => {
            sync.sync_client_prefs = on_off(rest)?;
            "prefs.ini sync updated".into()
        }
        "settle" => {
            sync.settle_seconds = one_arg(rest, "settle <seconds>")?
                .parse()
                .map_err(|_| "settle takes a number of seconds")?;
            "Settle time updated".into()
        }
        "keep-backups" => {
            sync.keep_backups = one_arg(rest, "keep-backups <n>")?
                .parse::<usize>()
                .map_err(|_| "keep-backups takes a number")?
                .max(1);
            "Backup count updated".into()
        }
        other => return Err(format!("unknown command `{other}`; run `help`")),
    })
}

fn load(data_dir: &Path) -> Config {
    autosync::locations_for(data_dir).1
}

fn edit(
    data_dir: &Path,
    change: impl FnOnce(&mut AutoSyncConfig) -> Result<String, String>,
) -> Result<(), String> {
    let path = Locations::new(data_dir.to_path_buf(), None).config_file();
    let mut config = Config::load(&path);
    let message = change(&mut config.auto_sync)?;
    config.save(&path)?;
    println!("{message}");
    Ok(())
}

fn log_file(data_dir: &Path) -> PathBuf {
    data_dir.join("autosync.log")
}

fn append_log(path: &Path, line: &str) {
    // Keep the log small: start over past 1 MB
    if fs::metadata(path).is_ok_and(|m| m.len() > 1_000_000) {
        let _ = fs::remove_file(path);
    }
    let stamp = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
        let _ = writeln!(file, "[{stamp}] {line}");
    }
}

// Only one watcher may run, or two would race on the same files.
fn already_watching(data_dir: &Path) -> bool {
    let lock = data_dir.join("autosync.pid");
    let me = std::process::id();
    if let Some(pid) = fs::read_to_string(&lock)
        .ok()
        .and_then(|s| s.trim().parse::<u32>().ok())
        && pid != me
        && let Ok(mut system) = sysinfo::System::new()
    {
        let pid = sysinfo::Pid::from_u32(pid);
        system.refresh_processes(sysinfo::ProcessesToUpdate::Some(&[pid]), true);
        if let (Some(other), Ok(exe)) = (system.process(pid), std::env::current_exe())
            && exe.file_name().is_some_and(|name| other.name() == name)
        {
            return true;
        }
    }
    let _ = fs::create_dir_all(data_dir);
    let _ = fs::write(&lock, me.to_string());
    false
}

fn watch(data_dir: &Path, hidden: bool) -> Result<(), String> {
    if already_watching(data_dir) {
        println!("The auto sync watcher is already running");
        return Ok(());
    }
    #[cfg(windows)]
    if hidden {
        // Started at sign-in: drop the console window, log to the file only
        unsafe {
            windows_sys::Win32::System::Console::FreeConsole();
        }
    }
    let log_path = log_file(data_dir);
    let stop = AtomicBool::new(false);
    autosync::watch_loop(data_dir, &stop, &mut |line| {
        if !hidden {
            println!("{line}");
        }
        append_log(&log_path, line);
    });
    Ok(())
}

fn now(data_dir: &Path) -> Result<(), String> {
    let (locations, config) = autosync::locations_for(data_dir);
    let mut probe = SystemProbe::new(&config.auto_sync.client_processes);
    let (plan, report) = autosync::sync_now(&locations, &config.auto_sync, &mut probe)?;
    for warning in &plan.warnings {
        println!("Warning: {warning}");
    }
    println!("{}", autosync::describe(&report));
    append_log(&log_file(data_dir), &autosync::describe(&report));
    Ok(())
}

fn status(data_dir: &Path) -> Result<(), String> {
    let (locations, config) = autosync::locations_for(data_dir);
    let sync = &config.auto_sync;
    println!("Auto sync: {}", if sync.enabled { "on" } else { "off" });
    println!(
        "Starts at sign-in: {}",
        if startup::is_set() { "yes" } else { "no" }
    );
    println!("Server: {}", sync.server.display_name());
    println!(
        "Main account: {}",
        sync.source_account.as_deref().unwrap_or("not set")
    );
    println!(
        "Main character: {}",
        sync.source_character.as_deref().unwrap_or("not set")
    );
    println!(
        "Main read from profile: {}",
        sync.source_profile
            .as_deref()
            .unwrap_or("whichever was saved last")
    );
    println!(
        "Target profiles: {}",
        if sync.target_profiles.is_empty() {
            "all".to_string()
        } else {
            sync.target_profiles.join(", ")
        }
    );
    if !sync.only_targets.is_empty() {
        println!("Only: {}", sync.only_targets.join(", "));
    }
    if !sync.exclude.is_empty() {
        println!("Excluded: {}", sync.exclude.join(", "));
    }
    println!(
        "prefs.ini between profiles: {}",
        if sync.sync_client_prefs { "on" } else { "off" }
    );
    print_groups(sync);

    let mut probe = SystemProbe::new(&sync.client_processes);
    println!("EVE clients running now: {}", probe.running_clients());

    let data = scan::load_app_data(&locations)?;
    let plan = autosync::plan(sync, &data);
    for warning in &plan.warnings {
        println!("Warning: {warning}");
    }
    for kind in &plan.kinds {
        println!(
            "{} source {} -> {} target(s)",
            kind_label(kind.kind),
            kind.source.display(),
            kind.targets.len()
        );
        for target in &kind.targets {
            println!("    {}", target.display());
        }
    }
    if let Some(source) = &plan.prefs_source {
        println!(
            "prefs.ini source {} -> {} target(s)",
            source.display(),
            plan.prefs_targets.len()
        );
    }
    if let Some(last) = autosync::load_last_run(&locations) {
        println!(
            "Last run changing files: {} file(s) at unix time {} (undo puts them back)",
            last.backups.len(),
            last.finished_at
        );
    }
    Ok(())
}

fn kind_label(kind: SettingsKind) -> &'static str {
    match kind {
        SettingsKind::User => "Account",
        SettingsKind::Char => "Character",
    }
}

fn print_groups(sync: &AutoSyncConfig) {
    for kind in [SettingsKind::User, SettingsKind::Char] {
        let on = sync.included_groups(kind);
        let all: Vec<String> = COPY_GROUPS
            .iter()
            .filter(|g| g.applies_to(kind))
            .map(|g| {
                if on.contains(&g.id) {
                    format!("[x] {}", g.id)
                } else {
                    format!("[ ] {}", g.id)
                }
            })
            .collect();
        println!("{} groups: {}", kind_label(kind), all.join("  "));
    }
}

fn list(data_dir: &Path) -> Result<(), String> {
    let (locations, config) = autosync::locations_for(data_dir);
    let mut data = scan::load_app_data(&locations)?;
    let ids = data.esi_character_ids();
    if !ids.is_empty() {
        data.apply_character_details(&esi::fetch_character_details(&ids));
    }
    let sync = &config.auto_sync;
    for server in &data.servers {
        println!("{}", server.info.id.display_name());
        for profile in &server.profiles {
            println!("  Profile {}", profile.name);
            for entry in profile.accounts.iter().chain(&profile.characters) {
                let role = if sync.source_id(entry.kind) == Some(entry.id.as_str()) {
                    " (main)"
                } else if sync.is_excluded(&entry.id) {
                    " (excluded)"
                } else {
                    ""
                };
                println!(
                    "    {:<9} {:<12} {}{}",
                    kind_label(entry.kind),
                    entry.id,
                    entry.display_name,
                    role
                );
            }
        }
    }
    Ok(())
}

fn undo(data_dir: &Path) -> Result<(), String> {
    let (locations, config) = autosync::locations_for(data_dir);
    if SystemProbe::new(&config.auto_sync.client_processes).running_clients() > 0 {
        return Err("Close every EVE client first, or it will overwrite the restore".into());
    }
    let last = autosync::load_last_run(&locations).ok_or("No automatic sync to undo")?;
    let restored = autosync::undo(&last)?;
    let _ = fs::remove_file(autosync::last_run_file(&locations));
    println!(
        "Put back {restored} file(s). Turn auto sync off first if you want them to stay that way."
    );
    Ok(())
}

fn restore(data_dir: &Path, id: &str) -> Result<(), String> {
    let (locations, config) = autosync::locations_for(data_dir);
    if SystemProbe::new(&config.auto_sync.client_processes).running_clients() > 0 {
        return Err("Close every EVE client first, or it will overwrite the restore".into());
    }
    let data = scan::load_app_data(&locations)?;
    let mut restored = 0;
    for entry in data.entries().filter(|e| e.id == id) {
        let path = Path::new(&entry.path);
        match autosync::restore_latest(path) {
            Ok(backup) => {
                restored += 1;
                println!("{} <- {}", path.display(), backup.display());
            }
            Err(e) => println!("{e}"),
        }
    }
    if restored == 0 {
        return Err(format!("Nothing restored for {id}"));
    }
    println!("Exclude {id} if the next sync should leave it alone.");
    Ok(())
}

fn set_startup(enabled: bool) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let command = format!("\"{}\" watch --hidden", exe.display());
    startup::set(enabled, &command)?;
    println!(
        "{}",
        if enabled {
            "The watcher now starts at sign-in"
        } else {
            "The watcher no longer starts at sign-in"
        }
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Vec<String> {
        list.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn settings_commands_edit_the_config() {
        let mut sync = AutoSyncConfig::default();
        apply_setting(&mut sync, "enable", &[]).unwrap();
        apply_setting(&mut sync, "main-account", &args(&["123"])).unwrap();
        apply_setting(&mut sync, "main-character", &args(&["2112345678"])).unwrap();
        apply_setting(&mut sync, "exclude", &args(&["5", "6"])).unwrap();
        apply_setting(&mut sync, "include", &args(&["5"])).unwrap();
        apply_setting(&mut sync, "profiles", &args(&["Default", "Alt"])).unwrap();
        apply_setting(
            &mut sync,
            "groups",
            &args(&["account", "overview", "audio"]),
        )
        .unwrap();
        apply_setting(&mut sync, "client-prefs", &args(&["on"])).unwrap();
        apply_setting(&mut sync, "settle", &args(&["30"])).unwrap();
        assert!(sync.enabled);
        assert_eq!(sync.source_account.as_deref(), Some("123"));
        assert_eq!(sync.source_character.as_deref(), Some("2112345678"));
        assert_eq!(sync.exclude, vec!["6"]);
        assert_eq!(sync.target_profiles, vec!["Default", "Alt"]);
        assert_eq!(
            sync.included_groups(SettingsKind::User),
            vec!["overview", "audio"]
        );
        assert!(sync.sync_client_prefs);
        assert_eq!(sync.settle_seconds, 30);

        apply_setting(&mut sync, "groups", &args(&["account", "default"])).unwrap();
        assert!(sync.account_groups.is_none());
        apply_setting(&mut sync, "profiles", &args(&["all"])).unwrap();
        assert!(sync.target_profiles.is_empty());
    }

    #[test]
    fn bad_input_is_refused() {
        let mut sync = AutoSyncConfig::default();
        assert!(apply_setting(&mut sync, "main-account", &args(&["abc"])).is_err());
        assert!(apply_setting(&mut sync, "groups", &args(&["account", "windows"])).is_err());
        assert!(apply_setting(&mut sync, "groups", &args(&["character", "windows"])).is_ok());
        assert!(apply_setting(&mut sync, "client-prefs", &args(&["maybe"])).is_err());
        assert!(apply_setting(&mut sync, "nonsense", &[]).is_err());
    }

    #[test]
    fn edits_are_saved_to_the_shared_config() {
        let dir = std::env::temp_dir().join(format!("eve-wrench-sync-cli-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        // An existing app setting must survive
        fs::write(
            dir.join("settings.json"),
            r#"{"autoBackup":false,"theme":"dark"}"#,
        )
        .unwrap();
        run_command(&dir, &args(&["main-account", "42"])).unwrap();
        run_command(&dir, &args(&["enable"])).unwrap();
        let config = load(&dir);
        assert!(!config.auto_backup);
        assert!(config.auto_sync.enabled);
        assert_eq!(config.auto_sync.source_account.as_deref(), Some("42"));
        let _ = fs::remove_dir_all(&dir);
    }
}
