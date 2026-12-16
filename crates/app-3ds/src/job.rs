//! Makes a seed on a worker thread: finds the game, fills, patches, and saves the result.

use std::ffi::CString;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use modinfo::Settings;

use crate::{memory, progress};

pub const APP_DIR: &str = "sdmc:/3ds/albw-rando";
pub const PRESET_DIR: &str = "sdmc:/3ds/albw-rando/presets";
pub const MODEL_DIR: &str = "sdmc:/3ds/albw-rando/models";
pub const VOICE_DIR: &str = "sdmc:/3ds/albw-rando/voices";
pub const SIMULATE_OLD: &str = "sdmc:/3ds/albw-rando/simulate-old.txt";
/// If this file exists, a run starts on launch with default rules. For testing with no buttons.
pub const AUTOSTART: &str = "sdmc:/3ds/albw-rando/autostart.txt";
const LOG: &str = "sdmc:/3ds/albw-rando/last-run.log";
/// If this file exists, the app opens the rules page whose number it holds. For testing.
pub const TEST_PAGE: &str = "sdmc:/3ds/albw-rando/test-page.txt";
/// What the startup check for the game found.
pub const CHECK_LOG: &str = "sdmc:/3ds/albw-rando/game-check.log";
/// What the app did to start copying the game files.
pub const COPY_LOG: &str = "sdmc:/3ds/albw-rando/game-copy.log";
const IMAGE: &str = "sdmc:/3ds/albw-rando/game.cci";
/// The game files that the plugin copied from the installed game or game card. The folder holds
/// `romfs/`, `exheader.bin`, and `done.txt`, which the plugin writes last.
const GAME_COPY: &str = "sdmc:/3ds/albw-rando/game";
/// Where the app saves the plugin for Luma to load, as Luma names SD card paths.
const PLUGIN_FILE: &str = "/3ds/albw-rando/albw-files.3gx";
/// This app's title ID when installed as a CIA.
const APP_TITLE_ID: u64 = 0x0004_0000_0FA1_B000;
const EXHEADER: &str = "sdmc:/3ds/albw-rando/exheader.bin";
const BUILD_DIR: &str = "sdmc:/3ds/albw-rando/build";
const SPILL_DIR: &str = "sdmc:/3ds/albw-rando/tmp";
/// Seeds made without ModMoon, one folder each, named `NNNN-seed-<seed>`. The active one is moved
/// to the game's Luma folder and moved back when another one is chosen.
const SEED_LIBRARY: &str = "sdmc:/3ds/albw-rando/seeds";
/// Written in the game's Luma folder while it holds a seed from the library. Names that seed's
/// folder, so it goes back under the same name. A Luma folder without it holds someone else's mod.
const ACTIVE_NOTE: &str = "albw-rando-seed.txt";
/// Who switches seeds when ModMoon is installed: `modmoon` or `app`. Missing until the player picks.
const SEED_SWITCHER: &str = "sdmc:/3ds/albw-rando/seed-switching.txt";
/// One `NNNN-seed-<seed>.json` per seed made. The number grows, so names sort oldest first.
pub const SPOILER_DIR: &str = "sdmc:/3ds/albw-rando/spoilers";
/// Archipelago patch files from the host, `.apalbw3ds`.
pub const AP_DIR: &str = "sdmc:/3ds/albw-rando/ap";
const MODMOON_ROOT: &str = "sdmc:/3ds/ModMoon";
const MODMOON_SETTINGS: &str = "sdmc:/3ds/ModMoon/settings.txt";
const LUMA_TITLES: &str = "sdmc:/luma/titles";
const TITLE_ID: u64 = 0x0004_0000_000E_C300;
const MOUNT: &str = "albw";

/// Memory the patcher leaves for everything its count of Rust memory does not see: thread stacks,
/// graphics, fonts, and the allocator's own bookkeeping. The patcher may use the rest of what the
/// console gave the app, and frees only as much as the next archive needs when it runs short.
const PATCH_MARGIN_MB: usize = 12;
/// The largest free block the patcher keeps, for the biggest pieces one archive needs at once.
const PATCH_HEADROOM_MB: usize = 10;

pub struct Request {
    pub seed: u32,
    /// The seed's name, or empty for "Seed <number>".
    pub seed_title: String,
    /// A number the player typed is kept. Otherwise a seed that cannot work is replaced.
    pub seed_was_typed: bool,
    pub settings: Settings,
    pub preset_name: String,
    pub new_memory: bool,
    /// Folder names under `MODEL_DIR` and `VOICE_DIR`.
    pub model: Option<String>,
    pub voice: Option<String>,
    /// An Archipelago patch file under `AP_DIR` and the look-only choices. When given, the game is
    /// rebuilt from the patch, and `seed`, `settings`, and `preset_name` are not used.
    pub archipelago: Option<(String, ap_patch::Looks)>,
}

/// Lists the Archipelago patch files, newest first, creating the folder so people can find it.
pub fn list_patches() -> Vec<String> {
    let _ = fs::create_dir_all(AP_DIR);
    let Ok(entries) = fs::read_dir(AP_DIR) else {
        return Vec::new();
    };
    let mut found: Vec<(std::time::SystemTime, String)> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_owned();
            let wanted = Path::new(&name).extension().is_some_and(|ext| ext.eq_ignore_ascii_case(ap_patch::EXTENSION));
            let time = entry.metadata().and_then(|meta| meta.modified()).unwrap_or(std::time::UNIX_EPOCH);
            wanted.then_some((time, name))
        })
        .collect();
    found.sort();
    found.reverse();
    found.into_iter().map(|(_, name)| name).collect()
}

fn read_patch_file(name: &str) -> Result<ap_patch::Patch, String> {
    let bytes = fs::read(Path::new(AP_DIR).join(name)).map_err(|err| format!("Can't read {name}: {err}"))?;
    ap_patch::read(&bytes)
}

/// Reads a patch file for the confirm page.
pub fn read_patch(name: &str) -> Result<ui_core::menu::PatchSummary, String> {
    let patch = read_patch_file(name)?;
    Ok(ui_core::menu::PatchSummary {
        file: name.to_owned(),
        player: patch.player_name.clone(),
        seed: patch.seed,
        version: patch.version.clone(),
        lines: ap_patch::describe(&patch),
    })
}

/// Finds a mod's `romfs` folder. Archives often wrap it in one more folder, such as the title ID.
pub fn romfs_of(folder: &Path) -> Option<PathBuf> {
    let direct = folder.join("romfs");
    if direct.is_dir() {
        return Some(direct);
    }
    fs::read_dir(folder).ok()?.flatten().map(|entry| entry.path().join("romfs")).find(|path| path.is_dir())
}

/// The saved spoiler logs' names without the extension, newest first.
pub fn list_spoilers() -> Vec<String> {
    let Ok(entries) = fs::read_dir(SPOILER_DIR) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter_map(|entry| entry.file_name().to_str()?.strip_suffix(".json").map(str::to_owned))
        .collect();
    names.sort();
    names.reverse();
    names
}

/// Reads a saved spoiler log for the menu.
pub fn read_spoiler(name: &str) -> Result<ui_core::spoiler::Spoiler, String> {
    let text = fs::read_to_string(format!("{SPOILER_DIR}/{name}.json")).map_err(|err| format!("Could not read the log: {err}"))?;
    ui_core::spoiler::parse(&text)
}

/// Writes the spoiler log in the randomizer's own format, so other tools can read it too.
fn save_spoiler(seed_info: &randomizer::SeedInfo) -> Result<String, String> {
    fs::create_dir_all(SPOILER_DIR).map_err(|err| format!("Could not create {SPOILER_DIR}: {err}"))?;
    let next = list_spoilers().iter().filter_map(|name| name.split('-').next()?.parse::<u32>().ok()).max().map_or(1, |n| n + 1);
    let path = format!("{SPOILER_DIR}/{next:04}-seed-{}.json", seed_info.seed);
    let text = serde_json::to_string_pretty(seed_info).map_err(|err| format!("Could not write the spoiler log: {err}"))?;
    fs::write(&path, text).map_err(|err| format!("Could not save {path}: {err}"))?;
    Ok(path.trim_start_matches("sdmc:").to_owned())
}

/// Lists the usable mods in a folder, creating the folder so people can find where they go.
pub fn list_mods(folder: &str) -> Vec<String> {
    let _ = fs::create_dir_all(folder);
    let Ok(entries) = fs::read_dir(folder) else {
        return Vec::new();
    };
    let mut names: Vec<String> = entries
        .flatten()
        .filter(|entry| romfs_of(&entry.path()).is_some())
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Copies one mod's untouched files into the finished patch, and logs what happened. Returns
/// false on any problem.
/// Renames items in the message archives under `output` with the `names.txt` beside a model's
/// romfs folder (made by the model editor). Returns how many archives changed.
fn rename_items(model_romfs: &Path, output: &Path) -> Result<usize, String> {
    let Some(text) = model_romfs.parent().and_then(|folder| fs::read_to_string(folder.join("names.txt")).ok()) else {
        return Ok(0);
    };
    let renames = ui_core::rename::parse_names(&text);
    let mut languages: Vec<&str> = renames.iter().map(|r| r.language.as_str()).collect();
    languages.sort_unstable();
    languages.dedup();
    let mut changed = 0;
    for language in languages {
        let Ok(entries) = fs::read_dir(output.join(language)) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map_or(true, |ext| ext != "szs") {
                continue;
            }
            let packed = fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let sarc = rom::files::yaz0::decompress(&packed).map_err(|err| format!("{}: {err}", path.display()))?;
            drop(packed);
            if let Some(renamed) = ui_core::rename::rename_sarc(&sarc, &renames, language) {
                drop(sarc);
                fs::write(&path, rom::files::yaz0::compress(&renamed)).map_err(|err| format!("{}: {err}", path.display()))?;
                changed += 1;
            }
        }
    }
    Ok(changed)
}

fn finish_mod(name: &str, source: &Path, output: &Path) -> bool {
    let on_file = |done: u32, total: u32| on_progress(progress::job_phase::ADDING_MODS, done, total);
    let report = rom::mods::copy_missing(source, output, &on_file);
    log(&format!("Mod {name}: copied {}, built into the patch {}", report.copied, report.kept.len()));
    for file in &report.kept {
        log(&format!("Mod {name} built into the patch: {file}"));
    }
    for failure in &report.failures {
        log(&format!("Mod {name} left out {failure}"));
    }
    report.failures.is_empty()
}

static REQUEST: Mutex<Option<Request>> = Mutex::new(None);

pub fn set_request(request: Request) {
    *REQUEST.lock().unwrap() = Some(request);
}

/// Stays open during a run, because opening a file needs memory that a failing run may not have.
static LOG_FILE: Mutex<Option<fs::File>> = Mutex::new(None);

pub fn log(line: &str) {
    let Ok(mut file) = LOG_FILE.try_lock() else {
        return;
    };
    if file.is_none() {
        *file = OpenOptions::new().create(true).append(true).open(LOG).ok();
    }
    if let Some(file) = file.as_mut() {
        let _ = writeln!(file, "{line}");
        let _ = file.flush();
    }
}

fn now_ms() -> u64 {
    // SAFETY: Reads the system clock only.
    unsafe { ctru_sys::osGetTime() }
}

static LAST_PHASE: Mutex<&str> = Mutex::new("");

/// Passed to the randomizer as its progress hook.
pub fn on_progress(phase: &'static str, done: u32, total: u32) {
    memory::stop_here_if_closing();
    let mut last = LAST_PHASE.lock().unwrap();
    if *last != phase {
        *last = phase;
        log(&format!(
            "{} ms  {phase}  [{}]  [{}]",
            now_ms() % 100_000_000,
            memory::heap_state(),
            rom::spill::io::report()
        ));
    }
    drop(last);
    progress::report(phase, done, total);
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Location {
    Installed,
    Card,
    Folder,
}

enum Source {
    /// A RomFS folder, either mounted from the game or the plugin's copy, with the exheader.
    Mounted { root: String, exheader: Vec<u8> },
    Image,
}

impl Source {
    fn is_romfs_mount(&self) -> bool {
        matches!(self, Source::Mounted { root, .. } if root.starts_with(MOUNT))
    }
}

/// What the check for the game found.
pub struct GameCheck {
    source: Option<(Location, Source)>,
    /// Where the game is installed or inserted when its files are not on the SD card yet, so the
    /// plugin can copy them.
    pub copy_from: Option<ctru_sys::FS_MediaType>,
    /// A short description for the home page.
    pub summary: String,
    /// Result codes, for the logs.
    pub details: Vec<String>,
}

impl GameCheck {
    /// True when the app found game files it can read.
    pub fn found(&self) -> bool {
        self.source.is_some()
    }
}

/// Asks the system whether the game is on a medium. `Err` holds the failing result code.
fn title_present(media: ctru_sys::FS_MediaType) -> Result<bool, i32> {
    // SAFETY: The calls are paired, and each pointer outlives its call. `amExit` balances `amInit`.
    unsafe {
        let result = ctru_sys::amInit();
        if result < 0 {
            return Err(result);
        }
        let mut count = 0u32;
        let mut result = ctru_sys::AM_GetTitleCount(media, &mut count);
        let mut titles = vec![0u64; count as usize];
        let mut read = 0u32;
        if result >= 0 && count > 0 {
            result = ctru_sys::AM_GetTitleList(&mut read, media, count, titles.as_mut_ptr());
        }
        ctru_sys::amExit();
        if result < 0 {
            return Err(result);
        }
        Ok(titles.iter().take(read as usize).any(|&title| title == TITLE_ID))
    }
}

/// Reads the plugin's copy of the game files, if it finished. `Err` says why it can't be used.
fn read_copy() -> Result<Option<Vec<u8>>, String> {
    if !Path::new(&format!("{GAME_COPY}/done.txt")).exists() {
        return Ok(None);
    }
    let exheader = fs::read(format!("{GAME_COPY}/exheader.bin")).map_err(|err| format!("no exheader.bin: {err}"))?;
    if exheader.len() != 0x400 || exheader[0x200..0x208] != TITLE_ID.to_le_bytes() {
        return Err("exheader.bin is not this game's".to_owned());
    }
    Ok(Some(restore_code_sizes(exheader)?))
}

/// Start addresses and original sizes of the game's code segments, from its exheader.
const TEXT: (u32, u32) = (0x0010_0000, 0x0059_211C);
const RODATA: (u32, u32) = (0x0069_3000, 0x0006_B5F8);
const DATA_ADDRESS: u32 = 0x006F_F000;

/// Puts back the original code sizes in an exheader.
///
/// When a seed is active, Luma hands out the seed's exheader, whose text and rodata sizes the
/// randomizer grew to fit its own code. Patching on top of that runs out of room
/// ("rodata segment overflow"). The randomizer changes only these two sizes, so resetting them
/// gives back the game's own exheader.
fn restore_code_sizes(mut exheader: Vec<u8>) -> Result<Vec<u8>, String> {
    let word = |exheader: &[u8], at: usize| u32::from_le_bytes(exheader[at..at + 4].try_into().unwrap());
    if word(&exheader, 0x10) != TEXT.0 || word(&exheader, 0x20) != RODATA.0 || word(&exheader, 0x30) != DATA_ADDRESS {
        return Err("the exheader's code layout is not this game's".to_owned());
    }
    exheader[0x18..0x1C].copy_from_slice(&TEXT.1.to_le_bytes());
    exheader[0x28..0x2C].copy_from_slice(&RODATA.1.to_le_bytes());
    Ok(exheader)
}

/// Looks for the game files copied to the SD card, then on this console, then on the game card,
/// then in the app's folder.
pub fn check_game() -> GameCheck {
    let name = CString::new(MOUNT).expect("name has no zero byte");
    let mut details = Vec::new();
    match read_copy() {
        Ok(Some(exheader)) => {
            return GameCheck {
                source: Some((Location::Folder, Source::Mounted { root: format!("{GAME_COPY}/romfs/"), exheader })),
                copy_from: None,
                summary: "Game: files copied from your game.".to_owned(),
                details: vec![format!("Using the game files in {GAME_COPY}.")],
            };
        }
        Ok(None) => details.push(format!("No game files in {GAME_COPY}.")),
        Err(err) => details.push(format!("The game files in {GAME_COPY} can't be used: {err}")),
    }
    let mut unreadable = Vec::new();
    let mut copy_from = None;
    for (label, place, location, media) in [
        ("installed", "installed on this 3DS", Location::Installed, ctru_sys::MEDIATYPE_SD),
        ("game card", "the game card", Location::Card, ctru_sys::MEDIATYPE_GAME_CARD),
    ] {
        let present = match title_present(media) {
            Ok(found) => {
                details.push(format!("Looked for the {label} game: {}", if found { "found" } else { "not there" }));
                found
            }
            Err(code) => {
                details.push(format!("Looked for the {label} game: 0x{:08X}", code as u32));
                false
            }
        };
        // SAFETY: `name` outlives the call, and libctru copies it.
        let result = unsafe { ctru_sys::romfsMountFromTitle(TITLE_ID, media, name.as_ptr()) };
        details.push(format!("Read from the {label} game: 0x{:08X}", result as u32));
        if result >= 0 {
            match fs::read(EXHEADER) {
                Ok(exheader) => {
                    return GameCheck {
                        source: Some((location, Source::Mounted { root: format!("{MOUNT}:/"), exheader })),
                        copy_from: None,
                        summary: format!("Game: {place}."),
                        details,
                    };
                }
                Err(_) => {
                    details.push("Readable, but there is no exheader.bin.".to_owned());
                    // SAFETY: `name` outlives the call. This undoes the mount above, so the next
                    // place can use the same name.
                    let _ = unsafe { ctru_sys::romfsUnmount(name.as_ptr()) };
                }
            }
        }
        if present {
            unreadable.push(place);
            copy_from.get_or_insert(media);
        }
    }
    // The 3DS only lets a program open its own title's files (0xD9004676, "command not allowed"),
    // even with every file system permission, so an installed game is found but not read. The
    // plugin copies the files from inside the game instead.
    if Path::new(IMAGE).exists() {
        let note = unreadable.first().map_or(String::new(), |place| format!(" It is also {place}."));
        return GameCheck {
            source: Some((Location::Folder, Source::Image)),
            copy_from,
            summary: format!("Game: backup copy, /3ds/albw-rando/game.cci.{note}"),
            details,
        };
    }
    let summary = match unreadable.first() {
        Some(place) => format!("Game: {place}. Choose Copy Game Files once so the randomizer can read it."),
        None => "Game not found. Install A Link Between Worlds (USA) or insert the game card.".to_owned(),
    };
    GameCheck { source: None, copy_from, summary, details }
}

/// Reads archives from the game, to pick images from them. This ends the check.
pub fn game_archives(check: GameCheck, names: &[&str]) -> Result<Vec<Vec<u8>>, String> {
    let archive = |name: &&str| format!("Archive/{name}");
    match &check.source {
        Some((_, Source::Mounted { root, .. })) => {
            let archives = names.iter().map(|name| fs::read(format!("{root}{}", archive(name))).map_err(|err| err.to_string())).collect();
            finish_check(check);
            archives
        }
        Some((_, Source::Image)) => {
            let game = rom::Rom::load(IMAGE).map_err(|err| err.to_string())?;
            Ok(names.iter().map(|name| game.open(&archive(name))).collect())
        }
        None => Err("no game".to_owned()),
    }
}

/// The game's sound archive, which holds the player's voice.
const SOUND_ARCHIVE: &str = "World/Sound/Jack.bcsar";

/// Reads part of a file in the backup copy.
struct RomFile<'a>(&'a rom::Rom, &'static str);

impl ui_core::csar::ReadAt for RomFile<'_> {
    fn read_at(&mut self, offset: u64, len: usize) -> Result<Vec<u8>, String> {
        self.0.read_range(self.1, offset, len).map_err(|err| err.to_string())
    }
}

/// Reads voice clips from the game's own sound archive, a piece at a time.
pub fn game_voice_clips(names: &[&str]) -> Result<(Vec<ui_core::csar::Clip>, Vec<String>), String> {
    let check = check_game();
    let clips = match &check.source {
        Some((_, Source::Mounted { root, .. })) => fs::File::open(format!("{root}{SOUND_ARCHIVE}"))
            .map_err(|err| format!("{root}{SOUND_ARCHIVE}: {err}"))
            .and_then(|file| ui_core::csar::read_clips(&mut ui_core::csar::Seekable(file), names)),
        Some((_, Source::Image)) => rom::Rom::load(IMAGE)
            .map_err(|err| err.to_string())
            .and_then(|game| ui_core::csar::read_clips(&mut RomFile(&game, SOUND_ARCHIVE), names)),
        None => Err(check.summary.clone()),
    };
    finish_check(check);
    clips
}

/// Reads voice clips from a voice pack's sound archive.
pub fn mod_voice_clips(name: &str, names: &[&str]) -> Result<(Vec<ui_core::csar::Clip>, Vec<String>), String> {
    let romfs = romfs_of(&Path::new(VOICE_DIR).join(name)).ok_or("The voice pack has no romfs folder.")?;
    let file = fs::File::open(romfs.join(SOUND_ARCHIVE)).map_err(|_| "The voice pack has no Jack.bcsar.".to_owned())?;
    ui_core::csar::read_clips(&mut ui_core::csar::Seekable(std::io::BufReader::new(file)), names)
}

/// Lets the next check mount the game again.
pub fn finish_check(check: GameCheck) {
    if check.source.as_ref().is_some_and(|(_, source)| source.is_romfs_mount()) {
        let mount = CString::new(MOUNT).expect("name has no zero byte");
        // SAFETY: `mount` outlives the call. This undoes the mount that `check_game` made.
        let _ = unsafe { ctru_sys::romfsUnmount(mount.as_ptr()) };
    }
}

/// Finds the game, so a missing game fails right away instead of after the fill.
fn find_game() -> Result<Source, String> {
    let check = check_game();
    for line in &check.details {
        log(line);
    }
    log(&check.summary);
    match check.source {
        Some((_, source)) => Ok(source),
        None => Err(check.summary),
    }
}

fn load_game(source: Source) -> Result<rom::Rom, String> {
    match source {
        Source::Mounted { root, exheader } => rom::Rom::load_mounted(root, &exheader).map_err(|err| err.to_string()),
        Source::Image => rom::Rom::load(IMAGE).map_err(|err| err.to_string()),
    }
}

/// Picks a ModMoon slot for this title, without using the slot that ModMoon has moved out.
fn modmoon_slot(id: &str) -> (String, String) {
    let settings = fs::read_to_string(MODMOON_SETTINGS).ok();
    let folder = ui_core::modmoon::mods_folder(settings.as_deref().unwrap_or(""));
    let parent = format!("sdmc:{folder}{id}");
    let exists = |slot: u32| Path::new(&format!("{parent}/Slot_{slot}")).exists();
    let active = match &settings {
        Some(settings) => ui_core::modmoon::active_slot(settings, TITLE_ID),
        // With no settings to read, a mod in the Luma folder may have come from the first gap.
        None if Path::new(&format!("{LUMA_TITLES}/{id}")).exists() => Some(ui_core::modmoon::next_free_slot(None, exists)),
        None => None,
    };
    let slot = ui_core::modmoon::next_free_slot(active, exists);
    log(&format!("ModMoon folder {folder}, active slot {active:?}, using slot {slot}"));
    (parent, format!("Slot_{slot}"))
}

/// Where the game is to start it: installed on the SD card, or else the game card.
pub fn game_media() -> Option<ctru_sys::FS_MediaType> {
    [ctru_sys::MEDIATYPE_SD, ctru_sys::MEDIATYPE_GAME_CARD].into_iter().find(|&media| title_present(media).unwrap_or(false))
}

/// True when ModMoon is installed.
pub fn modmoon_installed() -> bool {
    Path::new(MODMOON_ROOT).is_dir()
}

/// The saved choice of who switches seeds: Some(true) for ModMoon, Some(false) for this app.
pub fn saved_seed_switcher() -> Option<bool> {
    match fs::read_to_string(SEED_SWITCHER).ok()?.trim() {
        "modmoon" => Some(true),
        "app" => Some(false),
        _ => None,
    }
}

pub fn save_seed_switcher(use_modmoon: bool) -> Result<(), String> {
    let _ = fs::create_dir_all(APP_DIR);
    fs::write(SEED_SWITCHER, if use_modmoon { "modmoon\n" } else { "app\n" }).map_err(|err| format!("Could not save the choice: {err}"))
}

/// True when ModMoon switches seeds, so the app only fills its slots. With ModMoon installed and
/// no choice saved yet, ModMoon does, as before the choice existed.
pub fn uses_modmoon() -> bool {
    modmoon_installed() && saved_seed_switcher() != Some(false)
}

/// The ModMoon slot that ModMoon has moved to the game's Luma folder, if any. ModMoon moves that
/// folder back into the slot when it opens, so the app must not put a seed there meanwhile.
fn modmoon_active_slot() -> Option<u32> {
    let settings = fs::read_to_string(MODMOON_SETTINGS).ok()?;
    ui_core::modmoon::active_slot(&settings, TITLE_ID)
}

/// The game's Luma folder, where the seed or mod that the game plays lives.
fn active_folder() -> String {
    format!("{LUMA_TITLES}/{TITLE_ID:016X}")
}

/// What the game's Luma folder holds: None when it is missing, Some("") for a mod this app did
/// not make, or Some(name) for the library seed with that folder name.
fn active_seed() -> Option<String> {
    let folder = active_folder();
    if !Path::new(&folder).is_dir() {
        return None;
    }
    let note = fs::read_to_string(format!("{folder}/{ACTIVE_NOTE}")).unwrap_or_default();
    let name = note.trim();
    Some(if is_seed_name(name) { name.to_owned() } else { String::new() })
}

/// A folder name that stays inside the library.
fn is_seed_name(name: &str) -> bool {
    !name.is_empty() && name != "." && name != ".." && !name.contains(['/', '\\', ':'])
}

/// The number at the start of a library folder's name, or 0 for names without one.
fn seed_number(name: &str) -> u32 {
    name.split('-').next().and_then(|number| number.parse().ok()).unwrap_or(0)
}

/// The library's seeds, newest first, with the active one marked.
pub fn list_seeds() -> Vec<ui_core::menu::SeedEntry> {
    let active = active_seed();
    let mut names: Vec<String> = fs::read_dir(SEED_LIBRARY)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
                .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if let Some(name) = active.as_ref().filter(|name| !name.is_empty()) {
        names.push(name.clone());
    }
    names.sort_by_key(|name| (std::cmp::Reverse(seed_number(name)), name.clone()));
    let mut seeds: Vec<_> = names
        .into_iter()
        .map(|name| {
            let is_active = active.as_deref() == Some(name.as_str());
            let folder = if is_active { active_folder() } else { format!("{SEED_LIBRARY}/{name}") };
            let desc = fs::read_to_string(format!("{folder}/desc.txt")).unwrap_or_default();
            let mut lines = desc.lines().map(str::trim).filter(|line| !line.is_empty());
            let title = lines.next().unwrap_or(&name).to_owned();
            let mut details: Vec<&str> = lines.filter(|line| *line != "ALBW Randomizer").collect();
            let saved = format!("Kept in /3ds/albw-rando/seeds/{name} when not active.");
            details.push(&saved);
            ui_core::menu::SeedEntry { title, details: details.join("   "), active: is_active, name }
        })
        .collect();
    if active.as_deref() == Some("") {
        seeds.insert(
            0,
            ui_core::menu::SeedEntry {
                name: String::new(),
                title: "Another Mod".to_owned(),
                details: format!(
                    "A mod this app didn't make is in /luma/titles/{TITLE_ID:016X}. Choosing a seed moves it to /3ds/albw-rando/seeds, so you can switch back to it here."
                ),
                active: true,
            },
        );
    }
    seeds
}

/// Makes the library seed `name` the one the game plays, or none for an unrandomized game. The
/// seed or mod there now goes to the library first. Returns what to tell the player.
pub fn use_seed(name: Option<&str>) -> Result<String, String> {
    if name.is_some_and(|name| !is_seed_name(name)) {
        return Err("That seed's folder name can't be used.".to_owned());
    }
    let active = active_folder();
    let current = active_seed();
    if current.is_some() && current.as_deref() == name {
        return Ok("That seed is already active.".to_owned());
    }
    if modmoon_installed() {
        if let Some(slot) = modmoon_active_slot() {
            return Err(format!(
                "ModMoon has its Slot {slot} active for A Link Between Worlds and would move it back when it opens. In ModMoon, turn off the mod for this game first, then try again."
            ));
        }
    }
    if let Some(current) = current {
        let back = if current.is_empty() {
            let number = (1u32..).find(|n| !Path::new(&format!("{SEED_LIBRARY}/other-mod-{n}")).exists()).expect("a free name exists");
            format!("other-mod-{number}")
        } else {
            current
        };
        let target = format!("{SEED_LIBRARY}/{back}");
        if Path::new(&target).exists() {
            return Err(format!("Could not put the active seed back: /3ds/albw-rando/seeds/{back} already exists."));
        }
        fs::create_dir_all(SEED_LIBRARY).map_err(|err| format!("Could not create the seeds folder: {err}"))?;
        fs::rename(&active, &target).map_err(|err| format!("Could not move the active seed to /3ds/albw-rando/seeds/{back}: {err}"))?;
        let _ = fs::remove_file(format!("{target}/{ACTIVE_NOTE}"));
        log(&format!("Moved the active seed to {target}"));
    }
    let Some(name) = name else {
        return Ok("The game starts unrandomized now. Your seeds are still here.".to_owned());
    };
    let source = format!("{SEED_LIBRARY}/{name}");
    fs::create_dir_all(LUMA_TITLES).map_err(|err| format!("Could not create /luma/titles: {err}"))?;
    fs::rename(&source, &active).map_err(|err| format!("Could not move the seed to /luma/titles: {err}. The game starts unrandomized for now."))?;
    // Without the note, the seed would come back as someone else's mod.
    if let Err(err) = fs::write(format!("{active}/{ACTIVE_NOTE}"), name) {
        let _ = fs::rename(&active, &source);
        return Err(format!("Could not mark the seed as active: {err}. The game starts unrandomized for now."));
    }
    log(&format!("Activated seed {name}"));
    Ok("Start the game to play it. Every seed shares the game's save files, so start a new file for a new seed.".to_owned())
}

/// Moves the finished patch to where the player will use it. Never touches an occupied slot.
/// Without ModMoon, the new seed also becomes the active one. Returns the lines to show.
fn save(seed: u32, title: &str, hash: &str, preset: &str, mods: &[String]) -> Result<Vec<String>, String> {
    let id = format!("{TITLE_ID:016X}");
    let source = format!("{BUILD_DIR}/{id}");
    let modmoon = uses_modmoon();
    let (parent, name) = if modmoon {
        modmoon_slot(&id)
    } else {
        let active = active_seed().map_or(0, |name| seed_number(&name));
        let library = fs::read_dir(SEED_LIBRARY)
            .map(|entries| entries.flatten().filter_map(|entry| Some(seed_number(entry.file_name().to_str()?))).max().unwrap_or(0))
            .unwrap_or(0);
        (SEED_LIBRARY.to_owned(), format!("{:04}-seed-{seed}", active.max(library) + 1))
    };
    let target = format!("{parent}/{name}");
    fs::create_dir_all(&parent).map_err(|err| format!("Could not create {parent}: {err}"))?;
    fs::rename(&source, &target).map_err(|err| format!("Could not move the patch to {target}: {err}"))?;
    let _ = fs::write(format!("{target}/desc.txt"), ui_core::modmoon::slot_description(seed, title, preset, hash, mods));
    let _ = fs::remove_dir_all(BUILD_DIR);
    let saved = target.trim_start_matches("sdmc:").to_owned();
    if modmoon {
        return Ok(vec![format!("Saved to {saved}"), "Pick it in ModMoon to play it.".to_owned()]);
    }
    // The seed is already saved, so a switch that fails is only reported.
    Ok(match use_seed(Some(&name)) {
        Ok(_) => vec!["Active now. Start the game to play it.".to_owned(), "Switch seeds under Your Seeds.".to_owned()],
        Err(err) => {
            log(&err);
            vec![format!("Saved to {saved}"), "It could not be made active. Try again under Your Seeds.".to_owned()]
        }
    })
}

fn random_seed() -> u32 {
    // SAFETY: Reads the system clock only. The mix spreads similar times across the seed range.
    let time = unsafe { ctru_sys::osGetTime() };
    (time as u32).wrapping_mul(2_654_435_761) ^ (time >> 32) as u32
}

fn run(request: Request) -> Result<(), String> {
    let Request { mut seed, seed_title, seed_was_typed, settings, mut preset_name, new_memory, model, voice, archipelago } = request;
    log(&format!("App version {}", env!("CARGO_PKG_VERSION")));
    // SAFETY: libctru sets this once during startup, before main.
    let heap_mb = unsafe { crate::__ctru_heap_size } as f32 / (1024.0 * 1024.0);
    log(&format!("Memory plan: {}, heap {heap_mb:.1} MB", if new_memory { "New 3DS" } else { "Old 3DS (small heap)" }));
    rom::spill::io::reset();
    // SAFETY: Takes no arguments and only reports which core runs this thread.
    let core = unsafe { ctru_sys::svcGetProcessorID() };
    log(&format!("Worker on core {core}"));
    if archipelago.is_none() {
        log(&format!("Seed {seed}, typed by the player: {seed_was_typed}"));
        log(&format!("Preset: {preset_name}"));
        match serde_json::to_string(&settings) {
            Ok(text) => log(&format!("Settings: {text}")),
            Err(err) => log(&format!("Settings could not be written: {err}")),
        }
    }
    log(&format!("Model: {}", model.as_deref().unwrap_or("Original")));
    log(&format!("Voice: {}", voice.as_deref().unwrap_or("Original")));

    // Listed now, so the log names a mod's files even if the patch stops partway.
    for (name, folder) in [(&voice, VOICE_DIR), (&model, MODEL_DIR)] {
        let Some(name) = name else { continue };
        let Some(source) = romfs_of(&Path::new(folder).join(name)) else { continue };
        match rom::mods::list(&source) {
            Ok(files) => {
                log(&format!("Mod {name}: {} files in {}", files.len(), source.display()));
                for (file, size) in files {
                    log(&format!("Mod {name} file: {file} ({size} bytes)"));
                }
            }
            Err(err) => log(&format!("Mod {name}: could not list files: {err}")),
        }
    }

    let source = find_game()?;

    let mut attempts = 0;
    let seed_info = if let Some((file, looks)) = &archipelago {
        log(&format!("Archipelago patch: {file}, looks {looks:?}"));
        progress::report("Reading the patch", 0, 0);
        let patch = read_patch_file(file)?;
        log(&format!("Patch version {}, player {}, seed {}", patch.version, patch.player_name, patch.seed));
        match serde_json::to_string(&patch.options) {
            Ok(text) => log(&format!("Patch options: {text}")),
            Err(err) => log(&format!("Patch options could not be written: {err}")),
        }
        progress::report("Rebuilding the multiworld layout", 0, 0);
        let info = ap_patch::build(&patch, *looks)?;
        seed = patch.seed;
        preset_name = format!("Archipelago: {}", patch.player_name);
        info
    } else {
        loop {
        attempts += 1;
        log(&format!("Fill: seed {seed}, attempt {attempts}"));
        match randomizer::build_seed(seed, settings.clone()) {
            Ok(info) => break info,
            Err(err) => {
                let reason = format!("{:?}", err.into_inner());
                log(&format!("Fill failed: {reason}"));
                if seed_was_typed {
                    return Err(format!("Seed {seed} cannot work with these rules. Try another number."));
                }
                if attempts >= ui_core::MAX_SEED_ATTEMPTS {
                    return Err(format!("These rules failed {attempts} times. Last problem: {reason}"));
                }
                seed = random_seed();
            }
        }
    }
    };
    log(&format!("Fill finished, peak {:.1} MB", memory::take_peak_mb()));

    let _ = fs::remove_dir_all(BUILD_DIR);
    let _ = fs::remove_dir_all(SPILL_DIR);
    let limit = memory::capacity().saturating_sub(PATCH_MARGIN_MB * 1024 * 1024);
    log(&format!("Patch memory limit {:.1} MB", limit as f32 / 1048576.0));
    rom::spill::configure(rom::spill::Budget {
        dir: SPILL_DIR.into(),
        limit,
        usage: memory::usage,
        // An Old 3DS has too little room to compress beside the archives it keeps, so they all go
        // to the SD card first. A New 3DS frees only what compressing needs.
        clear_before_compress: !new_memory,
        largest_free: Some(memory::largest_free),
        headroom: PATCH_HEADROOM_MB * 1024 * 1024,
    });
    progress::report("Patching regions", 0, 0);
    // A voice pack goes first, so it beats any sound file inside a model mod.
    let selected: Vec<(String, String, PathBuf)> = [(voice, VOICE_DIR, "Voice"), (model, MODEL_DIR, "Model")]
        .into_iter()
        .filter_map(|(name, folder, kind)| {
            let name = name?;
            let found = romfs_of(&Path::new(folder).join(&name));
            if found.is_none() {
                log(&format!("Mod {name}: no romfs folder"));
            }
            Some((format!("{kind}: {name}"), name, found?))
        })
        .collect();
    let result = load_game(source).and_then(|mut game| {
        save_map_pictures(&game);
        if !selected.is_empty() {
            game.overlay(selected.iter().map(|(_, _, folder)| folder.clone()).collect());
        }
        let on_fraction = |fraction: f32| on_progress("Compressing files", (fraction * 1000.0) as u32, 1000);
        randomizer::patch_loaded(&seed_info, game, Path::new(BUILD_DIR), Some(&on_fraction))
            .map_err(|err| format!("{:?}", err.into_inner()))
    });
    let stats = rom::spill::finish();
    log(&format!("Patch finished, peak {:.1} MB, {stats:?}", memory::take_peak_mb()));
    result?;

    let hash = seed_info.hash.text().to_owned();
    let output = Path::new(BUILD_DIR).join(format!("{TITLE_ID:016X}")).join("romfs");
    // A model may rename items (its names.txt). Its own message archives are renamed already;
    // the randomizer's text in the archives it wrote still has the usual names, so those are
    // renamed here, before the model's files fill in what the randomizer did not write.
    for (line, name, folder) in &selected {
        if line.starts_with("Model:") {
            match rename_items(folder, &output) {
                Ok(0) => {}
                Ok(count) => log(&format!("Mod {name}: renamed items in {count} message archives")),
                Err(err) => log(&format!("Mod {name}: item names not changed: {err}")),
            }
        }
    }
    let mut mods_ok = true;
    for (_, name, folder) in &selected {
        mods_ok &= finish_mod(name, folder, &output);
    }
    let mods: Vec<String> = selected.iter().rev().map(|(line, _, _)| line.clone()).collect();

    // The QoL plugin's logic map reads this file from the seed's folder. Archipelago seeds get none,
    // as the multiworld's logic is not on the console; the plugin connects them to the client.
    if !seed_info.is_archipelago() {
        let started = now_ms();
        let map = randomizer::tracker::map_data(&seed_info);
        let path = Path::new(BUILD_DIR).join(format!("{TITLE_ID:016X}")).join(randomizer::tracker::MAP_FILE);
        match fs::write(&path, &map) {
            Ok(()) => log(&format!("Logic map: {} bytes in {} ms", map.len(), now_ms() - started)),
            Err(err) => log(&format!("Logic map not saved: {err}")),
        }
    }

    let mut lines = save(seed, &seed_title, &hash, &preset_name, &mods)?;
    log(&format!("Saved: {}, hash {hash}", lines.join(" ")));
    lines.push(format!("Seed {seed}   Hash {hash}"));
    // The seed is already saved, so a log that cannot be written is only reported.
    match save_spoiler(&seed_info) {
        Ok(spoiler) => log(&format!("Spoiler log saved to {spoiler}")),
        Err(err) => {
            log(&err);
            lines.push("The spoiler log could not be saved. See last-run.log.".to_owned());
        }
    }
    if !mods_ok {
        lines.push("Some mod files were left out. See last-run.log.".to_owned());
    }
    progress::set_result(lines);
    Ok(())
}

/// The worker thread's entry point.
pub extern "C" fn worker(_: *mut core::ffi::c_void) {
    *LOG_FILE.lock().unwrap() = None;
    let _ = fs::remove_file(LOG);
    log(&format!("{} ms  Started", now_ms() % 100_000_000));
    let request = REQUEST.lock().unwrap().take();
    let outcome = std::panic::catch_unwind(|| match request {
        Some(request) => run(request),
        None => Err("There was nothing to do.".to_owned()),
    });
    match outcome {
        Ok(Ok(())) => log(&format!("{} ms  RESULT: finished", now_ms() % 100_000_000)),
        Ok(Err(message)) => {
            log(&format!("RESULT: {message}"));
            progress::fail(&message);
        }
        Err(_) => {
            log("RESULT: stopped by panic");
            progress::fail("The patcher stopped unexpectedly.");
        }
    }
    let _ = fs::remove_dir_all(SPILL_DIR);
    progress::finish();
}

include!(concat!(env!("OUT_DIR"), "/plugin.rs"));

/// The plugin's request, which Luma passes to it in the plugin header's config words. The plugin
/// (`plugin/main.c`) reads the same layout.
const PLUGIN_REQUEST_MAGIC: u32 = 0x5742_4C41; // "ALBW"
const PLUGIN_REQUEST_VERSION: u32 = 1;

/// Sends one request to a service session. `words` fills the command buffer from the header on.
/// Returns the reply's result code and the command buffer.
///
/// # Safety
///
/// Any buffer descriptors in `words` must point at memory that outlives the call.
unsafe fn request(session: ctru_sys::Handle, words: &[u32]) -> (i32, [u32; 8]) {
    // SAFETY: The command buffer belongs to this thread and holds 64 words.
    unsafe {
        let command = ctru_sys::getThreadCommandBuffer();
        for (at, word) in words.iter().enumerate() {
            *command.add(at) = *word;
        }
        let mut result = ctru_sys::svcSendSyncRequest(session);
        if result >= 0 {
            result = *command.add(1) as i32;
        }
        let mut reply = [0u32; 8];
        for (at, word) in reply.iter_mut().enumerate() {
            *word = *command.add(at);
        }
        (result, reply)
    }
}

/// Sets up Luma to load the game files plugin the next time the game starts, then asks the
/// system to start the game when the app closes. The plugin copies the files to `GAME_COPY` and
/// comes back to the app. Returns what happened, for the log.
pub fn start_copy(media: ctru_sys::FS_MediaType) -> Result<Vec<String>, String> {
    // SAFETY: Reads a value libctru sets at startup.
    let return_to = if unsafe { ctru_sys::envIsHomebrew() } { 0 } else { APP_TITLE_ID };
    let config = [PLUGIN_REQUEST_MAGIC, PLUGIN_REQUEST_VERSION, return_to as u32, (return_to >> 32) as u32, u32::from(ctru_sys::MEDIATYPE_SD)];
    let mut details = set_plugin(PLUGIN_FILE, PLUGIN, &config)?;
    details.push(format!("Plugin set for the next launch, coming back to {return_to:016X}."));
    // Start the game without an active seed or mod, so the plugin saves the original header.
    let name = CString::new("Loader").expect("no zero byte");
    let mut loader: ctru_sys::Handle = 0;
    // SAFETY: The name outlives the call, and the session is closed below.
    let result = unsafe { ctru_sys::srvGetServiceHandle(&mut loader, name.as_ptr()) };
    if result >= 0 {
        // SAFETY: The request carries no buffers. The session is open.
        let (result, _) = unsafe { request(loader, &[0x0100_0000]) };
        // SAFETY: The session is open.
        let _ = unsafe { ctru_sys::svcCloseHandle(loader) };
        details.push(format!("Turned off game patching for one launch: 0x{:08X}", result as u32));
    } else {
        details.push(format!("No Luma loader service: 0x{:08X}", result as u32));
    }
    // SAFETY: Takes effect when the app closes.
    unsafe { ctru_sys::aptSetChainloader(TITLE_ID, media as u8) };
    Ok(details)
}

/// The QoL plugin's pictures of Hyrule and Lorule, made from the game's own large map. The
/// game's small map picture holds the map in a smaller square inside it, so the plugin draws
/// both of its views from the large one.
const MAP_PICTURES: [(&str, &str, usize, bool); 2] = [
    ("World/Layout/MapTexture/Lyt_FieldLight.bch", "sdmc:/3ds/albw-rando/qol/map2-hyrule-large.bin", 464, true),
    ("World/Layout/MapTexture/Lyt_FieldDark.bch", "sdmc:/3ds/albw-rando/qol/map2-lorule-large.bin", 464, true),
];

/// Makes the logic map's pictures from the player's game files, once. They stay on the SD card
/// and are never shared. Without them, the map draws plain ground.
fn save_map_pictures(game: &rom::Rom) {
    for (source, target, size, large) in MAP_PICTURES {
        if Path::new(target).exists() {
            continue;
        }
        let picture = game
            .read_range(source, 0, 4 << 20)
            .map_err(|err| err.to_string())
            .and_then(|data| ui_core::texture::map_picture(data, size, large));
        match picture {
            Ok(picture) => {
                let bytes: Vec<u8> = picture.iter().flat_map(|pixel| pixel.to_le_bytes()).collect();
                let _ = fs::create_dir_all("sdmc:/3ds/albw-rando/qol");
                if let Err(err) = fs::write(target, bytes) {
                    log(&format!("Map picture not saved: {err}"));
                }
            }
            Err(err) => log(&format!("Map picture from {source}: {err}")),
        }
    }
}

/// Where the app saves the QoL plugin for Luma to load.
const QOL_PLUGIN_FILE: &str = "/3ds/albw-rando/albw-qol.3gx";
/// The QoL plugin's request version (see overlay/main.c).
const QOL_REQUEST_VERSION: u32 = 2;

/// Sets up Luma to load the QoL plugin with these choices the next time the game starts, then
/// asks the system to start the game, with its active seed, when the app closes. `qol` holds the
/// timer (0 off, 1 on), then ZL's and ZR's action.
pub fn start_qol(media: ctru_sys::FS_MediaType, qol: [usize; 4]) -> Result<Vec<String>, String> {
    let config = [PLUGIN_REQUEST_MAGIC, QOL_REQUEST_VERSION, qol[0] as u32, qol[1] as u32, qol[2] as u32];
    let details = set_plugin(QOL_PLUGIN_FILE, QOL_PLUGIN, &config)?;
    // SAFETY: Takes effect when the app closes.
    unsafe { ctru_sys::aptSetChainloader(TITLE_ID, media as u8) };
    Ok(details)
}

/// Where Luma looks for a plugin to load with every launch of the game.
const LUMA_PLUGIN: &str = "sdmc:/luma/plugins/00040000000EC300/plugin.3gx";
/// Where another plugin in `LUMA_PLUGIN` is kept while this app's plugin is there.
const OTHER_PLUGIN: &str = "sdmc:/3ds/albw-rando/other-plugin.3gx";

/// True when `data` is this app's QoL plugin, of any version.
fn is_qol_plugin(data: &[u8]) -> bool {
    data.windows(19).any(|window| window == b"ALBW Randomizer QoL")
}

/// Puts the QoL plugin in Luma's folder for the game, so Luma loads it whenever the game starts,
/// or takes it out again. Another plugin found there is kept aside and put back afterwards.
pub fn set_always_load(on: bool) -> Result<Vec<String>, String> {
    let mut details = Vec::new();
    let current = fs::read(LUMA_PLUGIN).ok();
    if on {
        if let Some(other) = current.as_ref().filter(|data| !is_qol_plugin(data)) {
            if Path::new(OTHER_PLUGIN).exists() {
                return Err(format!("Another plugin is in Luma's folder for the game, and {OTHER_PLUGIN} already holds one, so neither was moved. Move one of them away first."));
            }
            fs::create_dir_all(APP_DIR).map_err(|err| format!("Could not make the app's folder: {err}"))?;
            fs::write(OTHER_PLUGIN, other).map_err(|err| format!("Could not keep the other plugin aside: {err}"))?;
            details.push(format!("The plugin that was there is kept in {OTHER_PLUGIN}."));
        }
        if current.as_deref() != Some(QOL_PLUGIN) {
            fs::create_dir_all("sdmc:/luma/plugins/00040000000EC300").map_err(|err| format!("Could not make Luma's plugin folder: {err}"))?;
            fs::write(LUMA_PLUGIN, QOL_PLUGIN).map_err(|err| format!("Could not save the plugin in Luma's folder: {err}"))?;
        }
        details.insert(0, "The plugin now loads whenever the game starts. Keep Luma's plugin loader on in the Rosalina menu (L+Down+SELECT).".to_owned());
        if let Ok(extra) = turn_on_plugin_loader() {
            details.extend(extra);
        }
    } else {
        if current.as_deref().is_some_and(is_qol_plugin) {
            fs::remove_file(LUMA_PLUGIN).map_err(|err| format!("Could not remove the plugin from Luma's folder: {err}"))?;
        }
        details.push("The plugin loads only when the game is started from this page.".to_owned());
        if Path::new(OTHER_PLUGIN).exists() && !Path::new(LUMA_PLUGIN).exists() {
            fs::rename(OTHER_PLUGIN, LUMA_PLUGIN).map_err(|err| format!("Could not put the other plugin back: {err}"))?;
            details.push("The plugin that was there before is back.".to_owned());
        }
    }
    Ok(details)
}

/// Turns on Luma's plugin loader if it is off.
fn turn_on_plugin_loader() -> Result<Vec<String>, String> {
    use ctru_sys as sys;
    let port = CString::new("plg:ldr").expect("no zero byte");
    let mut session: sys::Handle = 0;
    // SAFETY: The name outlives the call. The session is closed below.
    let result = unsafe { sys::svcConnectToPort(&mut session, port.as_ptr()) };
    if result < 0 {
        return Err(format!("Luma's plugin loader isn't running (0x{:08X}). Update Luma3DS to version 13 or newer.", result as u32));
    }
    let mut details = Vec::new();
    // SAFETY: These requests carry no buffers.
    let (result, reply) = unsafe { request(session, &[0x0002_0000]) };
    if result >= 0 && reply[2] == 0 {
        // SAFETY: As above.
        let (result, _) = unsafe { request(session, &[0x0003_0040, 1]) };
        if result >= 0 {
            details.push("Turned on Luma's plugin loader.".to_owned());
        }
    }
    // SAFETY: The session is open.
    let _ = unsafe { sys::svcCloseHandle(session) };
    Ok(details)
}

/// Saves `plugin` to `file` on the SD card and tells Luma's plugin loader to load it, with
/// `config` in its header, the next time the game starts, that one time only.
fn set_plugin(file: &str, plugin: &[u8], config_words: &[u32]) -> Result<Vec<String>, String> {
    use ctru_sys as sys;
    let mut details = Vec::new();
    fs::create_dir_all(APP_DIR).map_err(|err| format!("Could not make the app's folder: {err}"))?;
    fs::write(format!("sdmc:{file}"), plugin).map_err(|err| format!("Could not save the plugin to the SD card: {err}"))?;

    let port = CString::new("plg:ldr").expect("no zero byte");
    let mut session: sys::Handle = 0;
    // SAFETY: The name outlives the call. The session is closed below.
    let result = unsafe { sys::svcConnectToPort(&mut session, port.as_ptr()) };
    if result < 0 {
        return Err(format!("Luma's plugin loader isn't running (0x{:08X}). Update Luma3DS to version 13 or newer.", result as u32));
    }
    let outcome = (|| {
        // SAFETY: These requests carry no buffers.
        let (result, reply) = unsafe { request(session, &[0x0002_0000]) };
        if result < 0 {
            return Err(format!("Could not ask whether the plugin loader is on (0x{:08X}).", result as u32));
        }
        if reply[2] == 0 {
            // SAFETY: As above.
            let (result, _) = unsafe { request(session, &[0x0003_0040, 1]) };
            if result < 0 {
                return Err(format!("Could not turn on Luma's plugin loader (0x{:08X}).", result as u32));
            }
            details.push("Turned on Luma's plugin loader.".to_owned());
        }
        let mut path = [0u8; 256];
        path[..file.len()].copy_from_slice(file.as_bytes());
        let mut config = [0u32; 32];
        config[..config_words.len()].copy_from_slice(config_words);
        // No flash, no memory swapping, not kept after one launch, only for this game.
        let words = [0x0004_0084, 1 | (2 << 8), TITLE_ID as u32, (256 << 4) | 0xA, path.as_ptr() as u32, (128 << 4) | 0xA, config.as_ptr() as u32];
        // SAFETY: `path` and `config` outlive the request.
        let (result, _) = unsafe { request(session, &words) };
        if result < 0 {
            return Err(format!("Could not tell Luma to load the plugin (0x{:08X}).", result as u32));
        }
        Ok(())
    })();
    // SAFETY: The session is open.
    let _ = unsafe { sys::svcCloseHandle(session) };
    outcome?;
    Ok(details)
}
