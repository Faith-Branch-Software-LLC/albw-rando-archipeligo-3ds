//! Writes a test seed for checking item models and looks in the game: all four swords and both mails
//! are in Ravio's shop at 0 Rupees, and Link starts with Merge, so everything can be bought at once.
//!
//! Usage: dev-seed ROM OUTPUT_DIR [SEED]
//!
//! The seed is written to OUTPUT_DIR/<NAME> (NAME defaults to `dev-seed`) with a `desc.txt`, laid out
//! like the app's own seeds: copy that folder into `/3ds/albw-rando/seeds/` on the SD card and it shows
//! under Your Seeds, where it can be switched to like any other seed. The name has no number in front,
//! so the app's own seed numbering is not affected.
//!
//! MODS lists romfs folders to load under the seed, separated by colons, such as a model editor build
//! (`~/Downloads/albw-playable-models/Zelda/romfs`). They go in before the randomizer patches, as the
//! app does with the player's mods, so the seed's own text edits still apply on top of a mod's.
//!
//! It fills a normal seed (default settings, with Start with Merge on and Ravio's shop open), then swaps
//! the swords into shop slots 1-4 and the mails into 5 and 7. The items that were in those slots go
//! where the swords and mails were, so the seed keeps the same items. Logic is not checked after the swap: this is
//! for testing only, not for playing through. The output folder holds game data: never commit or share it.

use std::path::Path;

use modinfo::settings::RaviosShop;
use modinfo::Settings;
use randomizer::filler::filler_item::Item;
use randomizer::regions::hyrule::ravio::shop::SUBREGION as SHOP;

/// Renames items in the message archives under `output` with the `names.txt` beside a model's romfs
/// folder, as the app does (crates/app-3ds/src/job.rs). Returns how many archives changed.
fn rename_items(model_romfs: &Path, output: &Path) -> Result<usize, String> {
    let Some(text) = model_romfs.parent().and_then(|folder| std::fs::read_to_string(folder.join("names.txt")).ok()) else {
        return Ok(0);
    };
    let renames = ui_core::rename::parse_names(&text);
    let mut languages: Vec<&str> = renames.iter().map(|r| r.language.as_str()).collect();
    languages.sort_unstable();
    languages.dedup();
    let mut changed = 0;
    for language in languages {
        let Ok(entries) = std::fs::read_dir(output.join(language)) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().map_or(true, |ext| ext != "szs") {
                continue;
            }
            let packed = std::fs::read(&path).map_err(|err| format!("{}: {err}", path.display()))?;
            let sarc = rom::files::yaz0::decompress(&packed).map_err(|err| format!("{}: {err}", path.display()))?;
            if let Some(renamed) = ui_core::rename::rename_sarc(&sarc, &renames, language) {
                std::fs::write(&path, rom::files::yaz0::compress(&renamed)).map_err(|err| format!("{}: {err}", path.display()))?;
                changed += 1;
            }
        }
    }
    Ok(changed)
}

const SLOTS: [&str; 9] = [
    "Ravio's Shop (1)",
    "Ravio's Shop (2)",
    "Ravio's Shop (3)",
    "Ravio's Shop (4)",
    "Ravio's Shop (5)",
    "Ravio's Shop (6)",
    "Ravio's Shop (7)",
    "Ravio's Shop (8)",
    "Ravio's Shop (9)",
];

/// Prints the randomizer's warnings and errors, so a failed patch says why.
struct Printer;
impl log::Log for Printer {
    fn enabled(&self, metadata: &log::Metadata) -> bool {
        metadata.level() <= log::Level::Warn
    }
    fn log(&self, record: &log::Record) {
        if self.enabled(record.metadata()) {
            eprintln!("{}: {}", record.level(), record.args());
        }
    }
    fn flush(&self) {}
}

fn main() {
    let _ = log::set_logger(&Printer).map(|()| log::set_max_level(log::LevelFilter::Warn));
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (rom_path, output) = match args.as_slice() {
        [rom, out] | [rom, out, _] => (rom.clone(), out.clone()),
        _ => {
            eprintln!("Usage: dev-seed ROM OUTPUT_DIR [SEED]");
            std::process::exit(2);
        }
    };
    let seed: u32 = args.get(2).map_or(1, |s| s.parse().expect("SEED must be a number"));

    let mut settings: Settings = serde_json::from_str("{}").expect("settings");
    settings.start_with_merge = true;
    settings.ravios_shop = RaviosShop::Open;
    settings.sword_in_shop = false; // the swap below puts every sword there
    settings.yuganon_requirement = settings.lc_requirement; // matches the upstream CLI

    let mut seed_info = randomizer::build_seed(seed, settings).unwrap_or_else(|err| panic!("fill failed: {:?}", err.into_inner()));
    // Swords in slots 1-4, the mails in 5 and 7. Slot 6 is where the shop shows the Sand Rod; an
    // item placed there is drawn at the Sand Rod's spot, so the second mail skips it.
    let wanted = [
        (Item::Sword01, SLOTS[0]),
        (Item::Sword02, SLOTS[1]),
        (Item::Sword03, SLOTS[2]),
        (Item::Sword04, SLOTS[3]),
        (Item::Mail01, SLOTS[4]),
        (Item::Mail02, SLOTS[6]),
    ];
    for (item, slot) in wanted {
        if !seed_info.layout.swap_into(item, slot, SHOP) {
            panic!("{item:?} is not in this seed");
        }
    }
    for slot in SLOTS {
        seed_info.shop_prices.insert(slot.to_owned(), 0);
    }
    for slot in SLOTS {
        println!("{slot}: {}", seed_info.get_item_name(slot, SHOP).unwrap_or_default());
    }

    let mut game = rom::Rom::load(&rom_path).expect("load ROM");
    let mods: Vec<std::path::PathBuf> =
        std::env::var("MODS").map_or_else(|_| Vec::new(), |mods| mods.split(':').filter(|m| !m.is_empty()).map(Into::into).collect());
    if !mods.is_empty() {
        game.overlay(mods.clone());
    }
    std::fs::create_dir_all(&output).expect("make the output folder");
    randomizer::patch_loaded(&seed_info, game, Path::new(&output), None).expect("patch");
    let romfs = Path::new(&output).join("00040000000EC300/romfs");
    // A model's names.txt (beside its romfs folder) renames items in the randomizer's text too, as
    // the app does after randomizing (the randomizer writes names such as "Mail+").
    for source in &mods {
        match rename_items(source, &romfs) {
            Ok(0) => {}
            Ok(count) => println!("Mod {}: renamed items in {count} message archives", source.display()),
            Err(err) => panic!("Mod {}: item names not changed: {err}", source.display()),
        }
    }
    // Files a mod changes that the randomizer does not patch are copied as they are.
    for source in &mods {
        let report = rom::mods::copy_missing(source, &romfs, &|_, _| {});
        println!("Mod {}: {report:?}", source.display());
    }
    // Lay it out as one of the app's seeds: the title folder's contents in a named folder, with desc.txt.
    let name = std::env::var("NAME").unwrap_or_else(|_| "dev-seed".to_owned());
    if name.is_empty() || name.contains(['/', '\\', ':']) || name.starts_with('.') {
        panic!("NAME can't be used as a folder name");
    }
    let target = Path::new(&output).join(&name);
    if target.exists() {
        std::fs::remove_dir_all(&target).expect("replace the old seed folder");
    }
    std::fs::rename(Path::new(&output).join("00040000000EC300"), &target).expect("name the seed folder");
    let mut desc = format!(
        "Dev: swords and mails free\nALBW Randomizer\nSeed {seed}\nTest seed: all swords and mails in Ravio's shop for 0 Rupees, Merge from the start\n"
    );
    for source in &mods {
        desc.push_str(&format!("Mod: {}\n", source.display()));
    }
    std::fs::write(target.join("desc.txt"), desc).expect("write desc.txt");
    println!("Wrote {}. Copy that folder into /3ds/albw-rando/seeds/ on the SD card.", target.display());
}
