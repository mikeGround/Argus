//! Installed font families for the font choice, as fontconfig's folders hold
//! them.

use std::collections::BTreeMap;

use argus_view_logic::fonts::Family;
use fontdb::{Database, FaceInfo, Language, Style, Weight};

fn database() -> Database {
    let mut fonts = Database::new();
    fonts.load_system_fonts();
    fonts
}

/// The families' first regular faces, by the name they are saved under.
fn families(fonts: &Database) -> BTreeMap<&str, &FaceInfo> {
    let mut families: BTreeMap<&str, &FaceInfo> = BTreeMap::new();
    for face in fonts.faces() {
        // A family's English name comes first.
        let Some((name, _)) = face.families.first() else {
            continue;
        };
        // Hidden families are named so, as on other systems.
        if name.starts_with('.') || face.style != Style::Normal {
            continue;
        }
        let off = |face: &FaceInfo| face.weight.0.abs_diff(Weight::NORMAL.0);
        families
            .entry(name)
            .and_modify(|known| {
                if off(face) < off(known) {
                    *known = face;
                }
            })
            .or_insert(face);
    }
    families
}

/// The name of `face`'s family in `language` (a tag as `fr-FR`), or its first.
fn shown(face: &FaceInfo, language: &str) -> Option<String> {
    let wanted = language.split('-').next().unwrap_or(language);
    let named = |(_, of): &&(String, Language)| {
        of.primary_language().split(' ').next().is_some_and(|name| {
            wanted.eq_ignore_ascii_case(match name {
                "Chinese" => "zh",
                "Japanese" => "ja",
                "Korean" => "ko",
                "English" => "en",
                _ => "",
            })
        })
    };
    face.families
        .iter()
        .find(named)
        .or_else(|| face.families.first())
        .map(|(name, _)| name.clone())
}

fn covers(fonts: &Database, face: &FaceInfo, text: &str) -> Option<bool> {
    fonts.with_face_data(face.id, |data, index| {
        let font = ttf_parser::Face::parse(data, index).ok()?;
        Some(
            text.chars()
                .filter(|c| !c.is_whitespace())
                .all(|c| font.glyph_index(c).is_some()),
        )
    })?
}

/// Letters and digits the interface cannot do without.
const NEEDED: &str = "AZaz09%";

/// The installed families that can show interface text, with their names in
/// `language`, and whether they have the characters of `sample`. Opens every
/// family's regular face, so not on the interface's thread.
pub(crate) fn installed_families(language: &str, sample: &str) -> Vec<Family> {
    let fonts = database();
    families(&fonts)
        .into_iter()
        .filter(|(_, face)| covers(&fonts, face, NEEDED) == Some(true))
        .filter_map(|(name, face)| {
            Some(Family {
                shown: shown(face, language)?,
                name: name.to_owned(),
                monospaced: face.monospaced,
                covers: covers(&fonts, face, sample) == Some(true),
            })
        })
        .collect()
}

fn find<'a>(fonts: &'a Database, name: &str) -> Option<&'a FaceInfo> {
    fonts.faces().find(|face| {
        face.families
            .iter()
            .any(|(family, _)| family.eq_ignore_ascii_case(name))
    })
}

/// The name of the installed family `name` in `language`.
pub(crate) fn shown_family(name: &str, language: &str) -> Option<String> {
    shown(find(&database(), name)?, language)
}

/// Whether the installed family `name` can show interface text; none when it
/// is not installed.
pub(crate) fn family_usable(name: &str) -> Option<bool> {
    let fonts = database();
    let face = find(&fonts, name)?;
    Some(covers(&fonts, face, NEEDED) == Some(true))
}

/// The family fontconfig gives for interface text, or for text of one width:
/// what the interface is set in where none of the theme's own is installed.
pub(crate) fn desktop_family(mono: bool) -> Option<String> {
    let generic = if mono { "monospace" } else { "system-ui" };
    let output = std::process::Command::new("fc-match")
        .args(["-f", "%{family[0]}", generic])
        .stdin(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .output()
        .ok()
        .filter(|output| output.status.success())?;
    let name = String::from_utf8(output.stdout).ok()?;
    let name = name.trim();
    (!name.is_empty()).then(|| name.to_owned())
}
