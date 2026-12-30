//! Automatic settings sync: copies one main account's and one main
//! character's settings to every other account and character, but only while
//! no EVE client is running. A running client keeps its settings in memory and
//! writes them back when it closes, so a copy made underneath it would be
//! overwritten; syncing in the gap after the last client closes and before the
//! next one starts is what makes the result stick.
//!
//! Account files (`core_user_*.dat`) hold the overview, probe formations,
//! suppressed dialogs, audio, camera and tab groups; character files
//! (`core_char_*.dat`) hold window positions, sizes and lock state, the
//! Neocom, chat channels and info panels. Both kinds are synced, each from its
//! own source, so nothing account-wide is missed when only characters are
//! copied.

use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::backups::auto_backup;
use crate::copy::{COPY_GROUPS, preserve_excluded_groups};
use crate::locations::Locations;
use crate::marshal::{encode_settings_json, load_settings_json, unix_now};
use crate::model::{AppData, Server, SettingsEntry, SettingsKind};
use crate::scan::parse_backup_file;

/// Name given to backups taken before an automatic sync overwrites a file.
/// They use the normal backup naming, so they show up in the Backups tab.
pub const BACKUP_NAME: &str = "autosync";

/// Process names of the EVE game client. The launcher is not included: it
/// doesn't hold settings, and it is often left open between sessions.
pub const DEFAULT_CLIENT_PROCESSES: &[&str] = &["exefile.exe", "exefile"];

const LAST_RUN_FILE: &str = "autosync-last-run.json";

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(rename_all = "camelCase")]
pub struct AutoSyncConfig {
    #[serde(default)]
    pub enabled: bool,
    #[serde(default = "default_server")]
    pub server: Server,
    /// Account id (`core_user_<id>.dat`) whose account settings are copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_account: Option<String>,
    /// Character id (`core_char_<id>.dat`) whose character settings are copied.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_character: Option<String>,
    /// Settings profile the sources are read from (the part after
    /// `settings_`). When unset, the most recently saved copy of the source
    /// in any profile is used, which is the one the main last played on.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_profile: Option<String>,
    /// Profiles whose files receive the sync. Empty means every profile.
    #[serde(default)]
    pub target_profiles: Vec<String>,
    /// When non-empty, only these account and character ids are synced to.
    #[serde(default)]
    pub only_targets: Vec<String>,
    /// Account and character ids that are never synced to.
    #[serde(default)]
    pub exclude: Vec<String>,
    /// Account setting groups to copy (ids from `copy::COPY_GROUPS`). When
    /// unset, the groups that are on by default in a manual copy.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_groups: Option<Vec<String>>,
    /// Character setting groups to copy. When unset, the default groups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub character_groups: Option<Vec<String>>,
    /// Also copy the source profile's `prefs.ini` (graphics, window mode,
    /// sound device) to the other target profiles. Off by default because
    /// separate profiles are often kept precisely for different graphics.
    #[serde(default)]
    pub sync_client_prefs: bool,
    /// Seconds to wait after the last client closes before syncing, so the
    /// client has finished writing its files.
    #[serde(default = "default_settle")]
    pub settle_seconds: u64,
    /// How often the background watcher checks for running clients.
    #[serde(default = "default_poll")]
    pub poll_seconds: u64,
    /// Automatic-sync backups kept per file; older ones are deleted.
    #[serde(default = "default_keep")]
    pub keep_backups: usize,
    /// Process names that count as a running EVE client.
    #[serde(default = "default_processes")]
    pub client_processes: Vec<String>,
}

fn default_server() -> Server {
    Server::Tranquility
}
fn default_settle() -> u64 {
    15
}
fn default_poll() -> u64 {
    5
}
fn default_keep() -> usize {
    10
}
fn default_processes() -> Vec<String> {
    DEFAULT_CLIENT_PROCESSES
        .iter()
        .map(|s| s.to_string())
        .collect()
}

impl Default for AutoSyncConfig {
    fn default() -> Self {
        serde_json::from_str("{}").expect("defaults deserialize")
    }
}

impl AutoSyncConfig {
    fn chosen_groups(&self, kind: SettingsKind) -> Option<&Vec<String>> {
        match kind {
            SettingsKind::User => self.account_groups.as_ref(),
            SettingsKind::Char => self.character_groups.as_ref(),
        }
    }

    /// Groups this kind of file copies.
    pub fn included_groups(&self, kind: SettingsKind) -> Vec<&'static str> {
        let chosen = self.chosen_groups(kind);
        COPY_GROUPS
            .iter()
            .filter(|g| g.applies_to(kind))
            .filter(|g| match chosen {
                Some(list) => list.iter().any(|id| id == g.id),
                None => g.default_on,
            })
            .map(|g| g.id)
            .collect()
    }

    /// Groups this kind of file keeps from the target.
    pub fn excluded_groups(&self, kind: SettingsKind) -> Vec<&'static str> {
        let included = self.included_groups(kind);
        COPY_GROUPS
            .iter()
            .filter(|g| g.applies_to(kind) && !included.contains(&g.id))
            .map(|g| g.id)
            .collect()
    }

    fn is_target(&self, entry: &SettingsEntry) -> bool {
        if self.exclude.contains(&entry.id) {
            return false;
        }
        if !self.only_targets.is_empty() && !self.only_targets.contains(&entry.id) {
            return false;
        }
        self.target_profiles.is_empty() || self.target_profiles.contains(&entry.profile)
    }

    pub fn is_excluded(&self, id: &str) -> bool {
        self.exclude.iter().any(|e| e == id)
    }

    /// Ids in `only_targets` or `exclude` that are an id of the other list
    /// too are removed from the other, so the last choice wins.
    pub fn set_excluded(&mut self, id: &str, excluded: bool) {
        self.exclude.retain(|e| e != id);
        if excluded {
            self.exclude.push(id.to_string());
            self.only_targets.retain(|e| e != id);
        }
    }

    pub fn set_source(&mut self, kind: SettingsKind, id: &str, profile: Option<&str>) {
        match kind {
            SettingsKind::User => self.source_account = Some(id.to_string()),
            SettingsKind::Char => self.source_character = Some(id.to_string()),
        }
        if let Some(profile) = profile {
            self.source_profile = Some(profile.to_string());
        }
        // A main is never also a sync target
        self.set_excluded(id, false);
    }

    pub fn source_id(&self, kind: SettingsKind) -> Option<&str> {
        match kind {
            SettingsKind::User => self.source_account.as_deref(),
            SettingsKind::Char => self.source_character.as_deref(),
        }
    }
}

/// One kind of file to sync: a source and the files that receive it.
#[derive(Debug, Clone, PartialEq)]
pub struct KindPlan {
    pub kind: SettingsKind,
    pub source: PathBuf,
    pub targets: Vec<PathBuf>,
    pub excluded_groups: Vec<&'static str>,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct SyncPlan {
    pub kinds: Vec<KindPlan>,
    pub prefs_source: Option<PathBuf>,
    pub prefs_targets: Vec<PathBuf>,
    /// Problems that stop part of the sync, such as a source that no longer
    /// exists. The rest still runs.
    pub warnings: Vec<String>,
}

impl SyncPlan {
    pub fn target_count(&self) -> usize {
        self.kinds.iter().map(|k| k.targets.len()).sum::<usize>() + self.prefs_targets.len()
    }
}

fn find_source<'a>(
    config: &AutoSyncConfig,
    data: &'a AppData,
    kind: SettingsKind,
    id: &str,
) -> Option<&'a SettingsEntry> {
    data.entries()
        .filter(|e| e.kind == kind && e.server == config.server && e.id == id)
        .filter(|e| {
            config
                .source_profile
                .as_ref()
                .is_none_or(|p| *p == e.profile)
        })
        .max_by_key(|e| e.modified_time)
}

/// Works out what a sync would write, from a fresh scan.
pub fn plan(config: &AutoSyncConfig, data: &AppData) -> SyncPlan {
    let mut plan = SyncPlan::default();
    let mut source_profile_dir = None;

    for kind in [SettingsKind::User, SettingsKind::Char] {
        let label = match kind {
            SettingsKind::User => "account",
            SettingsKind::Char => "character",
        };
        let Some(id) = config.source_id(kind) else {
            plan.warnings.push(format!(
                "No main {label} is set, so {label} settings are not synced"
            ));
            continue;
        };
        let Some(source) = find_source(config, data, kind, id) else {
            plan.warnings.push(format!(
                "The main {label} {id} has no settings file on {}{}",
                config.server.display_name(),
                config
                    .source_profile
                    .as_ref()
                    .map(|p| format!(" in profile {p}"))
                    .unwrap_or_default()
            ));
            continue;
        };
        if source_profile_dir.is_none() {
            source_profile_dir = Path::new(&source.path).parent().map(Path::to_path_buf);
        }

        let mut targets: Vec<PathBuf> = data
            .entries()
            .filter(|e| e.kind == kind && e.server == config.server)
            .filter(|e| e.path != source.path)
            .filter(|e| config.is_target(e))
            .map(|e| PathBuf::from(&e.path))
            .collect();
        targets.sort();
        targets.dedup();

        plan.kinds.push(KindPlan {
            kind,
            source: PathBuf::from(&source.path),
            targets,
            excluded_groups: config.excluded_groups(kind),
        });
    }

    if config.sync_client_prefs
        && let Some(dir) = source_profile_dir
    {
        let source = dir.join("prefs.ini");
        if source.is_file() {
            let mut seen = HashSet::new();
            for profile in data
                .servers
                .iter()
                .filter(|s| s.info.id == config.server)
                .flat_map(|s| &s.profiles)
            {
                let profile_dir = PathBuf::from(&profile.path);
                if profile_dir == dir
                    || (!config.target_profiles.is_empty()
                        && !config.target_profiles.contains(&profile.name))
                {
                    continue;
                }
                let target = profile_dir.join("prefs.ini");
                if seen.insert(target.clone()) {
                    plan.prefs_targets.push(target);
                }
            }
            plan.prefs_source = Some(source);
        }
    }

    plan
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct SyncReport {
    pub written: Vec<PathBuf>,
    pub unchanged: Vec<PathBuf>,
    pub failed: Vec<(PathBuf, String)>,
    /// Backup taken of each written file, for undoing this run.
    pub backups: Vec<(PathBuf, PathBuf)>,
    /// Set when a client started mid-sync; files not reached yet are left
    /// alone and picked up after that client closes.
    pub aborted: bool,
    pub finished_at: u64,
}

fn backup_and_write(
    target: &Path,
    bytes: &[u8],
    keep: usize,
    report: &mut SyncReport,
) -> Result<(), String> {
    let backup = if target.exists() {
        Some(backup_any(target)?)
    } else {
        None
    };
    fs::write(target, bytes).map_err(|e| e.to_string())?;
    let _ = fs::set_times(
        target,
        fs::FileTimes::new().set_modified(std::time::SystemTime::now()),
    );
    if let Some(backup) = backup {
        report.backups.push((target.to_path_buf(), backup));
    }
    prune_backups(target, keep);
    report.written.push(target.to_path_buf());
    Ok(())
}

// Settings files use the app's backup naming; prefs.ini has no id, so it
// gets a plain timestamped copy next to the others.
fn backup_any(path: &Path) -> Result<PathBuf, String> {
    if path.file_name().is_some_and(|n| n == "prefs.ini") {
        let dir = path
            .parent()
            .ok_or("Could not determine profile directory")?
            .join("backups");
        fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        let dest = dir.join(format!(
            "{}_prefs_{}.ini.bak",
            BACKUP_NAME,
            unix_now_unique()
        ));
        fs::copy(path, &dest).map_err(|e| e.to_string())?;
        Ok(dest)
    } else {
        auto_backup(path, BACKUP_NAME)
    }
}

// Two prefs backups in the same second would share a name otherwise.
fn unix_now_unique() -> String {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos())
        .unwrap_or(0);
    format!("{}{:09}", unix_now(), nanos)
}

/// Automatic-sync backups of one file, newest first.
pub fn backups_of(target: &Path) -> Vec<PathBuf> {
    let Some(dir) = target.parent().map(|d| d.join("backups")) else {
        return Vec::new();
    };
    let Ok(entries) = fs::read_dir(&dir) else {
        return Vec::new();
    };
    let is_prefs = target.file_name().is_some_and(|n| n == "prefs.ini");
    let target_id = crate::scan::parse_core_filename(target).ok();

    let mut found: Vec<(String, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter_map(|path| {
            let name = path.file_name()?.to_str()?.to_string();
            if is_prefs {
                let stamp = name
                    .strip_prefix(&format!("{BACKUP_NAME}_prefs_"))?
                    .strip_suffix(".ini.bak")?
                    .to_string();
                return Some((format!("{stamp:0>30}"), path));
            }
            let backup = parse_backup_file(&path)?;
            let (kind, id) = target_id?;
            (backup.name == BACKUP_NAME && backup.kind == kind && backup.original_id == id)
                .then(|| (format!("{:0>30}", backup.timestamp), path))
        })
        .collect();
    found.sort_by(|a, b| b.cmp(a));
    found.into_iter().map(|(_, p)| p).collect()
}

fn prune_backups(target: &Path, keep: usize) {
    for old in backups_of(target).into_iter().skip(keep.max(1)) {
        let _ = fs::remove_file(old);
    }
}

/// Runs a plan. `clients_closed` is asked before every file is written, so a
/// client that starts mid-sync stops the run before it can be overwritten.
pub fn run(
    plan: &SyncPlan,
    keep_backups: usize,
    clients_closed: &mut dyn FnMut() -> bool,
) -> SyncReport {
    let mut report = SyncReport::default();

    'kinds: for kind_plan in &plan.kinds {
        let source_json = match load_settings_json(&kind_plan.source) {
            Ok((json, _)) => json,
            Err(e) => {
                for t in &kind_plan.targets {
                    report
                        .failed
                        .push((t.clone(), format!("source unreadable: {e}")));
                }
                continue;
            }
        };
        for target in &kind_plan.targets {
            if !clients_closed() {
                report.aborted = true;
                break 'kinds;
            }
            match sync_one(&source_json, target, &kind_plan.excluded_groups) {
                Ok(None) => report.unchanged.push(target.clone()),
                Ok(Some(bytes)) => {
                    if let Err(e) = backup_and_write(target, &bytes, keep_backups, &mut report) {
                        report.failed.push((target.clone(), e));
                    }
                }
                Err(e) => report.failed.push((target.clone(), e)),
            }
        }
    }

    if !report.aborted
        && let Some(source) = &plan.prefs_source
    {
        match fs::read(source) {
            Ok(bytes) => {
                for target in &plan.prefs_targets {
                    if !clients_closed() {
                        report.aborted = true;
                        break;
                    }
                    if fs::read(target).is_ok_and(|existing| existing == bytes) {
                        report.unchanged.push(target.clone());
                        continue;
                    }
                    if let Err(e) = backup_and_write(target, &bytes, keep_backups, &mut report) {
                        report.failed.push((target.clone(), e));
                    }
                }
            }
            Err(e) => {
                for t in &plan.prefs_targets {
                    report
                        .failed
                        .push((t.clone(), format!("source unreadable: {e}")));
                }
            }
        }
    }

    report.finished_at = unix_now();
    report
}

// Returns the bytes to write, or None when the target already matches.
fn sync_one(
    source_json: &Value,
    target: &Path,
    excluded_groups: &[&str],
) -> Result<Option<Vec<u8>>, String> {
    let existing = fs::read(target).map_err(|e| format!("Failed to read file: {e}"))?;
    let (target_json, had_crc) = load_settings_json(target)?;
    let mut result = source_json.clone();
    preserve_excluded_groups(&mut result, &target_json, excluded_groups)?;
    if result == target_json {
        return Ok(None);
    }
    let bytes = encode_settings_json(&result, had_crc)?;
    Ok((bytes != existing).then_some(bytes))
}

pub fn last_run_file(locations: &Locations) -> PathBuf {
    locations.data_dir().join(LAST_RUN_FILE)
}

pub fn save_last_run(locations: &Locations, report: &SyncReport) -> Result<(), String> {
    fs::create_dir_all(locations.data_dir()).map_err(|e| e.to_string())?;
    let json = serde_json::to_string_pretty(report).map_err(|e| e.to_string())?;
    fs::write(last_run_file(locations), json).map_err(|e| e.to_string())
}

pub fn load_last_run(locations: &Locations) -> Option<SyncReport> {
    let content = fs::read_to_string(last_run_file(locations)).ok()?;
    serde_json::from_str(&content).ok()
}

/// Puts back every file the given run overwrote, from the backups it took.
/// Returns how many files were restored.
pub fn undo(report: &SyncReport) -> Result<usize, String> {
    let mut restored = 0;
    let mut errors = Vec::new();
    for (target, backup) in &report.backups {
        match fs::copy(backup, target) {
            Ok(_) => restored += 1,
            Err(e) => errors.push(format!("{}: {e}", target.display())),
        }
    }
    if errors.is_empty() || restored > 0 {
        Ok(restored)
    } else {
        Err(errors.join("; "))
    }
}

/// Restores a file from its newest automatic-sync backup.
pub fn restore_latest(target: &Path) -> Result<PathBuf, String> {
    let backup = backups_of(target)
        .into_iter()
        .next()
        .ok_or_else(|| format!("No automatic-sync backup of {}", target.display()))?;
    fs::copy(&backup, target).map_err(|e| e.to_string())?;
    Ok(backup)
}

/// Counts running EVE clients.
pub trait ClientProbe {
    fn running_clients(&mut self) -> usize;
}

/// Probe backed by the operating system's process list.
pub struct SystemProbe {
    names: Vec<String>,
    system: Option<sysinfo::System>,
}

impl SystemProbe {
    pub fn new(names: &[String]) -> Self {
        Self {
            names: names.iter().map(|n| n.to_lowercase()).collect(),
            system: sysinfo::System::new().ok(),
        }
    }
}

impl ClientProbe for SystemProbe {
    fn running_clients(&mut self) -> usize {
        if self.system.is_none() {
            self.system = sysinfo::System::new().ok();
        }
        // Without a process list, report a client as running: skipping a sync
        // is safe, writing under a live client is not
        let Some(system) = self.system.as_mut() else {
            return 1;
        };
        system.refresh_processes_specifics(
            sysinfo::ProcessesToUpdate::All,
            true,
            sysinfo::ProcessRefreshKind::nothing(),
        );
        system
            .processes()
            .values()
            .filter(|p| {
                let name = p.name().to_string_lossy().to_lowercase();
                self.names.contains(&name)
            })
            .count()
    }
}

/// Decides when to sync: once at start-up if no client is running, and again
/// each time the last client has been closed for `settle`.
#[derive(Debug)]
pub struct Watcher {
    settle: Duration,
    pending: bool,
    closed_since: Option<Instant>,
}

impl Watcher {
    pub fn new(settle: Duration) -> Self {
        Self {
            settle,
            pending: true,
            closed_since: None,
        }
    }

    /// Feeds one observation; returns true when a sync should run now.
    pub fn tick(&mut self, running: usize, now: Instant) -> bool {
        if running > 0 {
            self.pending = true;
            self.closed_since = None;
            return false;
        }
        if !self.pending {
            return false;
        }
        let since = *self.closed_since.get_or_insert(now);
        if now.duration_since(since) >= self.settle {
            self.pending = false;
            self.closed_since = None;
            return true;
        }
        false
    }

    /// Asks for another sync at the next quiet moment, e.g. after an aborted
    /// run or a settings change.
    pub fn request(&mut self) {
        self.pending = true;
    }

    pub fn is_pending(&self) -> bool {
        self.pending
    }
}

/// Scans, plans and syncs once, refusing to start while a client runs.
/// The run is saved as the last run (for undo) when it wrote anything.
pub fn sync_now(
    locations: &Locations,
    config: &AutoSyncConfig,
    probe: &mut dyn ClientProbe,
) -> Result<(SyncPlan, SyncReport), String> {
    if probe.running_clients() > 0 {
        return Err("An EVE client is running; close every client first".into());
    }
    let data = crate::scan::load_app_data(locations)?;
    let plan = plan(config, &data);
    let report = run(&plan, config.keep_backups, &mut || {
        probe.running_clients() == 0
    });
    if !report.backups.is_empty() {
        save_last_run(locations, &report)?;
    }
    Ok((plan, report))
}

/// Locations as the app resolves them, from the config in `data_dir`.
pub fn locations_for(data_dir: &Path) -> (Locations, crate::config::Config) {
    let config =
        crate::config::Config::load(&Locations::new(data_dir.to_path_buf(), None).config_file());
    let locations = Locations::new(
        data_dir.to_path_buf(),
        config.custom_eve_path.as_ref().map(PathBuf::from),
    );
    (locations, config)
}

/// Background loop: re-reads the config every poll so changes made in the
/// app apply without a restart, and syncs whenever `Watcher` says so. Ends
/// when `stop` is set.
pub fn watch_loop(
    data_dir: &Path,
    stop: &std::sync::atomic::AtomicBool,
    log: &mut dyn FnMut(&str),
) {
    use std::sync::atomic::Ordering;

    let (_, config) = locations_for(data_dir);
    let mut last_config = config.auto_sync.clone();
    let mut watcher = Watcher::new(Duration::from_secs(last_config.settle_seconds));
    let mut probe = SystemProbe::new(&last_config.client_processes);
    log("Auto sync watcher started");

    while !stop.load(Ordering::Relaxed) {
        let (locations, config) = locations_for(data_dir);
        let sync = config.auto_sync;
        if sync != last_config {
            watcher = Watcher::new(Duration::from_secs(sync.settle_seconds));
            probe = SystemProbe::new(&sync.client_processes);
            last_config = sync.clone();
            log("Auto sync settings changed");
        }

        if sync.enabled && watcher.tick(probe.running_clients(), Instant::now()) {
            match crate::scan::load_app_data(&locations) {
                Ok(data) => {
                    let plan = plan(&sync, &data);
                    for warning in &plan.warnings {
                        log(&format!("Warning: {warning}"));
                    }
                    let report = run(&plan, sync.keep_backups, &mut || {
                        probe.running_clients() == 0
                    });
                    if !report.backups.is_empty()
                        && let Err(e) = save_last_run(&locations, &report)
                    {
                        log(&format!("Could not record the run for undo: {e}"));
                    }
                    log(&describe(&report));
                    if report.aborted {
                        watcher.request();
                    }
                }
                Err(e) => log(&format!("Scan failed: {e}")),
            }
        }

        let poll = Duration::from_secs(sync.poll_seconds.max(1));
        let until = Instant::now() + poll;
        while Instant::now() < until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(200));
        }
    }
    log("Auto sync watcher stopped");
}

/// One-line summary of a run.
pub fn describe(report: &SyncReport) -> String {
    let mut line = format!(
        "Synced {} file(s), {} already matched, {} failed",
        report.written.len(),
        report.unchanged.len(),
        report.failed.len()
    );
    if report.aborted {
        line.push_str("; stopped early because a client started");
    }
    for (path, error) in &report.failed {
        line.push_str(&format!("\n  {}: {error}", path.display()));
    }
    line
}

/// Startup at Windows sign-in, through the per-user Run key.
pub mod startup {
    pub const RUN_VALUE: &str = "EVE Wrench Auto Sync";

    #[cfg(target_os = "windows")]
    pub fn set(enabled: bool, command: &str) -> Result<(), String> {
        use std::process::Command;
        const KEY: &str = r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run";
        let status = if enabled {
            Command::new("reg")
                .args([
                    "add", KEY, "/v", RUN_VALUE, "/t", "REG_SZ", "/d", command, "/f",
                ])
                .status()
        } else {
            Command::new("reg")
                .args(["delete", KEY, "/v", RUN_VALUE, "/f"])
                .status()
        }
        .map_err(|e| e.to_string())?;
        if status.success() || !enabled {
            Ok(())
        } else {
            Err(format!("reg.exe exited with {status}"))
        }
    }

    #[cfg(target_os = "windows")]
    pub fn is_set() -> bool {
        std::process::Command::new("reg")
            .args([
                "query",
                r"HKCU\Software\Microsoft\Windows\CurrentVersion\Run",
                "/v",
                RUN_VALUE,
            ])
            .output()
            .is_ok_and(|o| o.status.success())
    }

    #[cfg(not(target_os = "windows"))]
    pub fn set(_enabled: bool, _command: &str) -> Result<(), String> {
        Err("Starting at sign-in is only set up automatically on Windows".into())
    }

    #[cfg(not(target_os = "windows"))]
    pub fn is_set() -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::{ProfileData, ServerData, ServerInfo};
    use serde_json::json;

    fn entry(dir: &Path, kind: SettingsKind, id: &str, profile: &str, mtime: u64) -> SettingsEntry {
        let k = match kind {
            SettingsKind::User => "user",
            SettingsKind::Char => "char",
        };
        SettingsEntry {
            path: dir
                .join(format!("core_{k}_{id}.dat"))
                .to_string_lossy()
                .into_owned(),
            id: id.into(),
            kind,
            server: Server::Tranquility,
            profile: profile.into(),
            display_name: id.into(),
            character: None,
            alias: None,
            modified_time: mtime,
        }
    }

    fn data_with(profiles: Vec<(PathBuf, &str, Vec<SettingsEntry>)>) -> AppData {
        AppData {
            servers: vec![ServerData {
                info: ServerInfo {
                    id: Server::Tranquility,
                    brackets_always_show: false,
                    server_paths: vec![],
                },
                profiles: profiles
                    .into_iter()
                    .map(|(path, name, entries)| ProfileData {
                        name: name.into(),
                        path: path.to_string_lossy().into_owned(),
                        install: None,
                        accounts: entries
                            .iter()
                            .filter(|e| e.kind == SettingsKind::User)
                            .cloned()
                            .collect(),
                        characters: entries
                            .iter()
                            .filter(|e| e.kind == SettingsKind::Char)
                            .cloned()
                            .collect(),
                    })
                    .collect(),
            }],
            backups: vec![],
        }
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("eve-wrench-autosync-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn write_settings(path: &Path, value: &Value) {
        fs::write(path, encode_settings_json(value, false).unwrap()).unwrap();
    }

    fn user_json(overview: &str, slots: &str) -> Value {
        json!({
            "bytes:overview": {"bytes:shipLabels": {"tuple": ["long:1", format!("utf8:{overview}")]}},
            "bytes:ui": {"bytes:slotOrder": {"tuple": ["long:1", format!("utf8:{slots}")]}},
        })
    }

    fn char_json(windows: &str, chat: &str) -> Value {
        json!({
            "bytes:windows": {"bytes:overview": {"tuple": ["long:1", format!("utf8:{windows}")]}},
            "bytes:ui": {"bytes:chatchannels": {"tuple": ["long:1", format!("utf8:{chat}")]}},
        })
    }

    #[test]
    fn default_config_copies_default_groups() {
        let config = AutoSyncConfig::default();
        assert!(!config.enabled);
        assert_eq!(config.settle_seconds, 15);
        let user = config.included_groups(SettingsKind::User);
        assert!(user.contains(&"overview"));
        assert!(!user.contains(&"slots"));
        assert!(
            config
                .excluded_groups(SettingsKind::User)
                .contains(&"slots")
        );
        let chars = config.included_groups(SettingsKind::Char);
        assert!(chars.contains(&"windows") && chars.contains(&"neocom"));
    }

    #[test]
    fn plan_picks_newest_source_and_filters_targets() {
        let a = PathBuf::from("/eve/settings_Default");
        let b = PathBuf::from("/eve/settings_Alt");
        let data = data_with(vec![
            (
                a.clone(),
                "Default",
                vec![
                    entry(&a, SettingsKind::User, "1", "Default", 10),
                    entry(&a, SettingsKind::User, "2", "Default", 10),
                    entry(&a, SettingsKind::User, "3", "Default", 10),
                    entry(&a, SettingsKind::Char, "100", "Default", 10),
                    entry(&a, SettingsKind::Char, "200", "Default", 10),
                ],
            ),
            (
                b.clone(),
                "Alt",
                vec![
                    entry(&b, SettingsKind::User, "1", "Alt", 50),
                    entry(&b, SettingsKind::Char, "100", "Alt", 5),
                    entry(&b, SettingsKind::Char, "300", "Alt", 5),
                ],
            ),
        ]);
        let mut config = AutoSyncConfig {
            source_account: Some("1".into()),
            source_character: Some("100".into()),
            ..Default::default()
        };
        config.set_excluded("3", true);

        let plan = plan(&config, &data);
        assert!(plan.warnings.is_empty());
        let user = &plan.kinds[0];
        // The Alt copy of account 1 is newer, so it is the source, and the
        // older copy in Default becomes a target
        assert_eq!(user.source, b.join("core_user_1.dat"));
        assert_eq!(
            user.targets,
            vec![a.join("core_user_1.dat"), a.join("core_user_2.dat")]
        );
        let chars = &plan.kinds[1];
        assert_eq!(chars.source, a.join("core_char_100.dat"));
        assert_eq!(chars.targets.len(), 3);

        config.target_profiles = vec!["Default".into()];
        config.source_profile = Some("Default".into());
        let plan2 = super::plan(&config, &data);
        assert_eq!(plan2.kinds[0].source, a.join("core_user_1.dat"));
        assert_eq!(plan2.kinds[0].targets, vec![a.join("core_user_2.dat")]);
        assert_eq!(plan2.kinds[1].targets, vec![a.join("core_char_200.dat")]);

        config.only_targets = vec!["200".into()];
        let plan3 = super::plan(&config, &data);
        assert!(plan3.kinds[0].targets.is_empty());
        assert_eq!(plan3.kinds[1].targets, vec![a.join("core_char_200.dat")]);
    }

    #[test]
    fn plan_warns_when_source_missing() {
        let data = data_with(vec![]);
        let config = AutoSyncConfig {
            source_account: Some("9".into()),
            ..Default::default()
        };
        let plan = plan(&config, &data);
        assert!(plan.kinds.is_empty());
        assert_eq!(plan.warnings.len(), 2);
    }

    #[test]
    fn run_syncs_backs_up_skips_unchanged_and_undoes() {
        let dir = temp_dir("run");
        let src_user = dir.join("core_user_1.dat");
        let dst_user = dir.join("core_user_2.dat");
        let src_char = dir.join("core_char_100.dat");
        let dst_char = dir.join("core_char_200.dat");
        write_settings(&src_user, &user_json("main-overview", "main-slots"));
        write_settings(&dst_user, &user_json("alt-overview", "alt-slots"));
        write_settings(&src_char, &char_json("main-windows", "main-chat"));
        write_settings(&dst_char, &char_json("alt-windows", "alt-chat"));
        let original_user = fs::read(&dst_user).unwrap();

        let config = AutoSyncConfig {
            character_groups: Some(vec!["windows".into()]),
            ..Default::default()
        };
        let plan = SyncPlan {
            kinds: vec![
                KindPlan {
                    kind: SettingsKind::User,
                    source: src_user.clone(),
                    targets: vec![dst_user.clone()],
                    excluded_groups: config.excluded_groups(SettingsKind::User),
                },
                KindPlan {
                    kind: SettingsKind::Char,
                    source: src_char.clone(),
                    targets: vec![dst_char.clone()],
                    excluded_groups: config.excluded_groups(SettingsKind::Char),
                },
            ],
            ..Default::default()
        };

        let report = run(&plan, 10, &mut || true);
        assert_eq!(report.written.len(), 2, "{report:?}");
        assert!(report.failed.is_empty());
        assert_eq!(report.backups.len(), 2);

        let (user, _) = load_settings_json(&dst_user).unwrap();
        // Overview follows the main, module slots (off by default) stay
        assert_eq!(user, user_json("main-overview", "alt-slots"));
        let (chars, _) = load_settings_json(&dst_char).unwrap();
        // Only window layout was chosen, so chat channels stay the alt's
        assert_eq!(chars, char_json("main-windows", "alt-chat"));
        assert_eq!(backups_of(&dst_user).len(), 1);

        // Nothing changed, so nothing is written or backed up again
        let again = run(&plan, 10, &mut || true);
        assert!(again.written.is_empty());
        assert_eq!(again.unchanged.len(), 2);
        assert_eq!(backups_of(&dst_user).len(), 1);

        assert_eq!(undo(&report).unwrap(), 2);
        assert_eq!(fs::read(&dst_user).unwrap(), original_user);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn run_stops_when_a_client_starts() {
        let dir = temp_dir("abort");
        let src = dir.join("core_user_1.dat");
        let t1 = dir.join("core_user_2.dat");
        let t2 = dir.join("core_user_3.dat");
        write_settings(&src, &user_json("main", "s"));
        write_settings(&t1, &user_json("a", "s"));
        write_settings(&t2, &user_json("b", "s"));
        let before = fs::read(&t2).unwrap();
        let plan = SyncPlan {
            kinds: vec![KindPlan {
                kind: SettingsKind::User,
                source: src,
                targets: vec![t1.clone(), t2.clone()],
                excluded_groups: vec![],
            }],
            ..Default::default()
        };
        let mut calls = 0;
        let report = run(&plan, 10, &mut || {
            calls += 1;
            calls == 1
        });
        assert!(report.aborted);
        assert_eq!(report.written, vec![t1]);
        assert_eq!(fs::read(&t2).unwrap(), before);
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn old_backups_are_pruned_and_latest_restores() {
        let dir = temp_dir("prune");
        let target = dir.join("core_char_5.dat");
        let backups = dir.join("backups");
        fs::create_dir_all(&backups).unwrap();
        for ts in [100u64, 200, 300] {
            fs::write(
                backups.join(format!("{BACKUP_NAME}_char_5_{ts}.bak")),
                ts.to_string(),
            )
            .unwrap();
        }
        // Another file's and a manual backup are never touched
        fs::write(backups.join(format!("{BACKUP_NAME}_char_6_50.bak")), "x").unwrap();
        fs::write(backups.join("mine_char_5_10.bak"), "x").unwrap();
        fs::write(&target, "current").unwrap();

        prune_backups(&target, 2);
        let left = backups_of(&target);
        assert_eq!(left.len(), 2);
        assert!(left[0].ends_with(format!("{BACKUP_NAME}_char_5_300.bak")));
        assert!(
            backups
                .join(format!("{BACKUP_NAME}_char_6_50.bak"))
                .exists()
        );
        assert!(backups.join("mine_char_5_10.bak").exists());

        restore_latest(&target).unwrap();
        assert_eq!(fs::read_to_string(&target).unwrap(), "300");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn client_prefs_copy_to_other_profiles() {
        let root = temp_dir("prefs");
        let main = root.join("settings_Default");
        let alt = root.join("settings_Alt");
        fs::create_dir_all(&main).unwrap();
        fs::create_dir_all(&alt).unwrap();
        fs::write(main.join("prefs.ini"), "windowMode=1\n").unwrap();
        fs::write(alt.join("prefs.ini"), "windowMode=0\n").unwrap();
        write_settings(&main.join("core_user_1.dat"), &user_json("o", "s"));

        let data = data_with(vec![
            (
                main.clone(),
                "Default",
                vec![entry(&main, SettingsKind::User, "1", "Default", 1)],
            ),
            (alt.clone(), "Alt", vec![]),
        ]);
        let config = AutoSyncConfig {
            source_account: Some("1".into()),
            sync_client_prefs: true,
            ..Default::default()
        };
        let plan = plan(&config, &data);
        assert_eq!(plan.prefs_targets, vec![alt.join("prefs.ini")]);
        let report = run(&plan, 10, &mut || true);
        assert_eq!(
            fs::read_to_string(alt.join("prefs.ini")).unwrap(),
            "windowMode=1\n"
        );
        assert_eq!(report.backups.len(), 1);
        assert_eq!(backups_of(&alt.join("prefs.ini")).len(), 1);
        undo(&report).unwrap();
        assert_eq!(
            fs::read_to_string(alt.join("prefs.ini")).unwrap(),
            "windowMode=0\n"
        );
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn watcher_syncs_at_start_and_after_last_client_closes() {
        let settle = Duration::from_secs(10);
        let mut w = Watcher::new(settle);
        let t0 = Instant::now();
        // Nothing running at start: sync once the settle time has passed
        assert!(!w.tick(0, t0));
        assert!(w.tick(0, t0 + settle));
        assert!(!w.tick(0, t0 + settle * 2));

        // Clients run, then close; a client that comes back resets the wait
        assert!(!w.tick(2, t0 + settle * 3));
        assert!(!w.tick(0, t0 + settle * 4));
        assert!(!w.tick(1, t0 + settle * 4 + Duration::from_secs(5)));
        assert!(!w.tick(0, t0 + settle * 5));
        assert!(!w.tick(0, t0 + settle * 5 + Duration::from_secs(9)));
        assert!(w.tick(0, t0 + settle * 6));
        assert!(!w.is_pending());

        w.request();
        assert!(!w.tick(0, t0 + settle * 7));
        assert!(w.tick(0, t0 + settle * 8));
    }

    #[cfg(unix)]
    #[test]
    fn system_probe_sees_a_running_process() {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .unwrap();
        let mut probe = SystemProbe::new(&["SLEEP".to_string()]);
        let seen = probe.running_clients();
        child.kill().unwrap();
        let _ = child.wait();
        assert!(seen >= 1);
        let mut none = SystemProbe::new(&["no-such-client.exe".to_string()]);
        assert_eq!(none.running_clients(), 0);
    }

    #[test]
    fn config_round_trips_with_defaults() {
        let config: AutoSyncConfig =
            serde_json::from_str(r#"{"enabled":true,"sourceAccount":"1","exclude":["5"]}"#)
                .unwrap();
        assert!(config.enabled);
        assert_eq!(config.client_processes, vec!["exefile.exe", "exefile"]);
        let json = serde_json::to_value(&config).unwrap();
        assert_eq!(json["sourceAccount"], "1");
        assert_eq!(json["server"], "tranquility");
    }

    #[test]
    fn setting_a_source_removes_it_from_exclusions() {
        let mut config = AutoSyncConfig::default();
        config.set_excluded("7", true);
        config.set_source(SettingsKind::Char, "7", Some("Default"));
        assert!(!config.is_excluded("7"));
        assert_eq!(config.source_character.as_deref(), Some("7"));
        assert_eq!(config.source_profile.as_deref(), Some("Default"));
    }
}
