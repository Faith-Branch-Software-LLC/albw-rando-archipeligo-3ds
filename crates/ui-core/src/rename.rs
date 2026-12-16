//! Renames items in the game's message files, for a model folder's `names.txt`.
//!
//! The model editor (a separate tool, kept outside this repo) renames items in the game's own message
//! archives and ships those in the model's romfs; the app loads them before randomizing. The
//! randomizer then writes its own text (hints, for example) with the usual item names, so after
//! randomizing the app renames the message archives it wrote too, with the same list.
//!
//! `names.txt` lines: language folder, old name, new name, separated by tabs; `#` starts a
//! comment. Names are replaced as whole words, longest first, outside control tags.
//!
//! Message archives are SARC files (inside Yaz0) of MSBT files. An MSBT file is a 0x20-byte
//! header, then sections (16-byte header: magic, size; data padded to 16 bytes with 0xAB). TXT2
//! holds a count, offsets, then UTF-16 strings ending in 0, where 0x0E starts a tag (group, type,
//! byte size, bytes) and 0x0F an end tag (group, type).

/// One rename from `names.txt`.
#[derive(Clone, Debug, PartialEq)]
pub struct Rename {
    pub language: String,
    pub old: String,
    pub new: String,
}

/// Reads `names.txt`. Lines that are not three tab-separated fields are skipped.
pub fn parse_names(text: &str) -> Vec<Rename> {
    text.lines()
        .filter(|line| !line.starts_with('#'))
        .filter_map(|line| {
            let mut fields = line.split('\t');
            let (language, old, new) = (fields.next()?, fields.next()?, fields.next()?);
            (fields.next().is_none() && !old.is_empty() && old != new)
                .then(|| Rename { language: language.to_owned(), old: old.to_owned(), new: new.to_owned() })
        })
        .collect()
}

fn u16_at(d: &[u8], at: usize) -> u16 {
    u16::from_le_bytes([d[at], d[at + 1]])
}

fn u32_at(d: &[u8], at: usize) -> u32 {
    u32::from_le_bytes([d[at], d[at + 1], d[at + 2], d[at + 3]])
}

fn is_word(c: char) -> bool {
    c.is_alphanumeric() || c == '_'
}

/// The renames plus new names that are not also old names, mapped to themselves, longest first:
/// text already showing a new name is left alone, so renaming twice (as the app does to archives
/// built from the model's renamed ones) never gives "Super Super Hookshot".
pub fn with_protected(mut pairs: Vec<(String, String)>) -> Vec<(String, String)> {
    let olds: Vec<String> = pairs.iter().map(|(old, _)| old.clone()).collect();
    let keep: Vec<(String, String)> =
        pairs.iter().filter(|(_, new)| !new.is_empty() && !olds.contains(new)).map(|(_, new)| (new.clone(), new.clone())).collect();
    for k in keep {
        if !pairs.contains(&k) {
            pairs.push(k);
        }
    }
    pairs.sort_by_key(|(old, _)| std::cmp::Reverse(old.len()));
    pairs
}

/// Replaces whole-word names in plain text. `pairs` must be sorted longest name first; a pair
/// whose two names are equal protects that name and is not counted.
fn rename_text(text: &str, pairs: &[(String, String)], count: &mut usize) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    let mut previous: Option<char> = None;
    'outer: while let Some(c) = rest.chars().next() {
        if !previous.is_some_and(is_word) {
            for (old, new) in pairs {
                if let Some(after) = rest.strip_prefix(old.as_str()) {
                    if !after.chars().next().is_some_and(is_word) {
                        out.push_str(new);
                        previous = old.chars().last();
                        rest = after;
                        if old != new {
                            *count += 1;
                        }
                        continue 'outer;
                    }
                }
            }
        }
        out.push(c);
        previous = Some(c);
        rest = &rest[c.len_utf8()..];
    }
    out
}

/// Renames one message (UTF-16 units, ending in 0). Returns None when nothing changed.
fn rename_message(units: &[u16], pairs: &[(String, String)]) -> Option<Vec<u16>> {
    let mut out = Vec::with_capacity(units.len());
    let mut text: Vec<u16> = Vec::new();
    let mut count = 0;
    let flush = |text: &mut Vec<u16>, out: &mut Vec<u16>, count: &mut usize| {
        if !text.is_empty() {
            let plain = String::from_utf16_lossy(text);
            out.extend(rename_text(&plain, pairs, count).encode_utf16());
            text.clear();
        }
    };
    let mut i = 0;
    while i < units.len() {
        let u = units[i];
        if u == 0 && i == units.len() - 1 {
            break;
        }
        if u == 0x0E || u == 0x0F {
            flush(&mut text, &mut out, &mut count);
            let n = if u == 0x0E { 4 + units.get(i + 3).copied().unwrap_or(0) as usize / 2 } else { 3 };
            let end = (i + n).min(units.len());
            out.extend_from_slice(&units[i..end]);
            i = end;
            continue;
        }
        text.push(u);
        i += 1;
    }
    flush(&mut text, &mut out, &mut count);
    out.push(0);
    (count > 0).then_some(out)
}

/// Renames the messages of one MSBT file. Returns None when nothing changed or the file is not
/// an MSBT file.
pub fn rename_msbt(data: &[u8], pairs: &[(String, String)]) -> Option<Vec<u8>> {
    if data.len() < 0x20 || &data[..8] != b"MsgStdBn" || u16_at(data, 8) != 0xFEFF {
        return None;
    }
    let count = u16_at(data, 0x0E) as usize;
    let mut sections = Vec::with_capacity(count);
    let mut at = 0x20;
    for _ in 0..count {
        let size = u32_at(data, at + 4) as usize;
        sections.push((&data[at..at + 4], &data[at + 16..at + 16 + size]));
        at = (at + 16 + size + 15) / 16 * 16;
    }
    let mut changed = false;
    let mut out = data[..0x20].to_vec();
    for (magic, body) in sections {
        let body = if magic == b"TXT2" {
            let n = u32_at(body, 0) as usize;
            let mut offsets: Vec<usize> = (0..n).map(|i| u32_at(body, 4 + 4 * i) as usize).collect();
            offsets.push(body.len());
            let mut texts = Vec::with_capacity(n);
            for i in 0..n {
                let raw = &body[offsets[i]..offsets[i + 1]];
                let units: Vec<u16> = raw.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                match rename_message(&units, pairs) {
                    Some(new) => {
                        changed = true;
                        texts.push(new);
                    }
                    None => texts.push(units),
                }
            }
            let mut new_body = (n as u32).to_le_bytes().to_vec();
            let mut place = 4 + 4 * n;
            for t in &texts {
                new_body.extend_from_slice(&(place as u32).to_le_bytes());
                place += 2 * t.len();
            }
            for t in &texts {
                for u in t {
                    new_body.extend_from_slice(&u.to_le_bytes());
                }
            }
            new_body
        } else {
            body.to_vec()
        };
        out.extend_from_slice(magic);
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&body);
        while out.len() % 16 != 0 {
            out.push(0xAB);
        }
    }
    let size = out.len() as u32;
    out[0x12..0x16].copy_from_slice(&size.to_le_bytes());
    changed.then_some(out)
}

/// Renames every message file in an uncompressed SARC archive. Returns the new archive, or None
/// when nothing changed. Files keep their order; data is aligned to 0x80 as the game's are.
pub fn rename_sarc(sarc: &[u8], renames: &[Rename], language: &str) -> Option<Vec<u8>> {
    let pairs: Vec<(String, String)> =
        renames.iter().filter(|r| r.language == language).map(|r| (r.old.clone(), r.new.clone())).collect();
    if pairs.is_empty() || sarc.len() < 0x20 || &sarc[..4] != b"SARC" || u16_at(sarc, 6) != 0xFEFF {
        return None;
    }
    let pairs = with_protected(pairs);
    let sfat = u16_at(sarc, 4) as usize;
    let data_start = u32_at(sarc, 12) as usize;
    let count = u16_at(sarc, sfat + 6) as usize;
    let entries: Vec<(usize, usize, usize)> = (0..count)
        .map(|i| {
            let e = sfat + 12 + 16 * i;
            (e, data_start + u32_at(sarc, e + 8) as usize, data_start + u32_at(sarc, e + 12) as usize)
        })
        .collect();
    let mut new_files: Vec<Option<Vec<u8>>> = Vec::with_capacity(count);
    let mut any = false;
    for &(_, start, end) in &entries {
        let renamed = rename_msbt(&sarc[start..end], &pairs);
        any |= renamed.is_some();
        new_files.push(renamed);
    }
    if !any {
        return None;
    }
    let mut out = sarc[..data_start].to_vec();
    let mut body = Vec::new();
    for (i, &(entry, start, end)) in entries.iter().enumerate() {
        while body.len() % 0x80 != 0 {
            body.push(0);
        }
        let file_start = body.len() as u32;
        body.extend_from_slice(new_files[i].as_deref().unwrap_or(&sarc[start..end]));
        out[entry + 8..entry + 12].copy_from_slice(&file_start.to_le_bytes());
        out[entry + 12..entry + 16].copy_from_slice(&(body.len() as u32).to_le_bytes());
    }
    out.extend_from_slice(&body);
    let size = out.len() as u32;
    out[8..12].copy_from_slice(&size.to_le_bytes());
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn msbt(messages: &[Vec<u16>]) -> Vec<u8> {
        let mut txt = (messages.len() as u32).to_le_bytes().to_vec();
        let mut place = 4 + 4 * messages.len();
        for m in messages {
            txt.extend_from_slice(&(place as u32).to_le_bytes());
            place += 2 * m.len();
        }
        for m in messages {
            for u in m {
                txt.extend_from_slice(&u.to_le_bytes());
            }
        }
        let mut out = b"MsgStdBn".to_vec();
        out.extend_from_slice(&[0xFF, 0xFE, 0, 0, 1, 3, 1, 0, 0, 0, 0, 0, 0, 0]);
        out.resize(0x20, 0);
        out.extend_from_slice(b"TXT2");
        out.extend_from_slice(&(txt.len() as u32).to_le_bytes());
        out.extend_from_slice(&[0; 8]);
        out.extend_from_slice(&txt);
        while out.len() % 16 != 0 {
            out.push(0xAB);
        }
        let size = out.len() as u32;
        out[0x12..0x16].copy_from_slice(&size.to_le_bytes());
        out
    }

    fn units(s: &str) -> Vec<u16> {
        s.encode_utf16().chain([0]).collect()
    }

    fn texts_of(data: &[u8]) -> Vec<String> {
        let body = &data[0x30..];
        let n = u32_at(body, 0) as usize;
        let mut offsets: Vec<usize> = (0..n).map(|i| u32_at(body, 4 + 4 * i) as usize).collect();
        offsets.push(u32_at(data, 0x24) as usize);
        (0..n)
            .map(|i| {
                let raw: Vec<u16> =
                    body[offsets[i]..offsets[i + 1]].chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
                String::from_utf16_lossy(&raw[..raw.len() - 1])
            })
            .collect()
    }

    #[test]
    fn reads_names_txt() {
        let names = parse_names("# comment\nUS_English\tHookshot\tGrapple\nbad line\nUS_French\tGrappin\tGrappin\n");
        assert_eq!(names, vec![Rename { language: "US_English".into(), old: "Hookshot".into(), new: "Grapple".into() }]);
    }

    #[test]
    fn renames_whole_words_longest_first_and_keeps_tags() {
        let pairs = with_protected(vec![("Nice Hookshot".to_owned(), "Fine Grapple".to_owned()), ("Hookshot".to_owned(), "Grapple".to_owned())]);
        // A colour tag (group 0, type 3, 2 bytes) around the name, as the game's texts have.
        let mut tagged = "Use the ".encode_utf16().collect::<Vec<_>>();
        tagged.extend([0x0E, 0, 3, 2, 1]);
        tagged.extend("Hookshot".encode_utf16());
        tagged.extend([0x0E, 0, 3, 2, 0xFFFF]);
        tagged.extend("!".encode_utf16());
        tagged.push(0);
        let file = msbt(&[units("A Nice Hookshot and a Hookshots"), tagged.clone(), units("Nothing")]);
        let out = rename_msbt(&file, &pairs).expect("changed");
        let texts = texts_of(&out);
        assert_eq!(texts[0], "A Fine Grapple and a Hookshots");
        assert!(texts[1].contains("Grapple") && texts[1].contains('\u{e}'));
        assert_eq!(texts[2], "Nothing");
        assert_eq!(rename_msbt(&msbt(&[units("Nothing")]), &pairs), None);
    }

    #[test]
    fn never_renames_twice() {
        let pairs = with_protected(vec![("Hookshot".to_owned(), "Super Hookshot".to_owned())]);
        let once = rename_msbt(&msbt(&[units("the Hookshot")]), &pairs).expect("changed");
        assert_eq!(texts_of(&once), vec!["the Super Hookshot"]);
        assert_eq!(rename_msbt(&once, &pairs), None);
    }

    #[test]
    fn rebuilds_an_archive() {
        let file = msbt(&[units("Get the Hookshot")]);
        let mut sarc = b"SARC".to_vec();
        sarc.extend_from_slice(&0x14u16.to_le_bytes());
        sarc.extend_from_slice(&0xFEFFu16.to_le_bytes());
        sarc.extend_from_slice(&[0; 4]); // size
        sarc.extend_from_slice(&0x80u32.to_le_bytes()); // data start
        sarc.extend_from_slice(&[0; 4]);
        sarc.extend_from_slice(b"SFAT");
        sarc.extend_from_slice(&0xCu16.to_le_bytes());
        sarc.extend_from_slice(&1u16.to_le_bytes());
        sarc.extend_from_slice(&0x65u32.to_le_bytes());
        sarc.extend_from_slice(&[0; 8]);
        sarc.extend_from_slice(&0u32.to_le_bytes());
        sarc.extend_from_slice(&(file.len() as u32).to_le_bytes());
        sarc.resize(0x80, 0);
        sarc.extend_from_slice(&file);
        let renames = parse_names("US_English\tHookshot\tGrapple");
        assert_eq!(rename_sarc(&sarc, &renames, "US_French"), None);
        let out = rename_sarc(&sarc, &renames, "US_English").expect("changed");
        let start = 0x80 + u32_at(&out, 0x20 + 8) as usize;
        let end = 0x80 + u32_at(&out, 0x20 + 12) as usize;
        assert_eq!(texts_of(&out[start..end]), vec!["Get the Grapple"]);
        assert_eq!(u32_at(&out, 8) as usize, out.len());
    }

    /// Checks against the model editor's Python renamer on the real game's archives:
    /// RENAME_CHECK=<folder> with <name>.sarc (unpacked game archive) and <name>.expected
    /// (the editor's result for names.txt in that folder).
    #[test]
    fn matches_the_editor() {
        let Ok(folder) = std::env::var("RENAME_CHECK") else { return };
        let names = parse_names(&std::fs::read_to_string(format!("{folder}/names.txt")).unwrap());
        for entry in std::fs::read_dir(&folder).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_some_and(|e| e == "sarc") {
                let expected = std::fs::read(path.with_extension("expected")).unwrap();
                let got = rename_sarc(&std::fs::read(&path).unwrap(), &names, "US_English").unwrap();
                assert!(got == expected, "{} differs from the editor's", path.display());
            }
        }
    }
}
