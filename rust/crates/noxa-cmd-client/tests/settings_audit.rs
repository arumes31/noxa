//! A setting that is saved but read by nothing outside the settings pages is a
//! switch without a wire, and so is one whose only readers are functions that
//! no other file mentions. The pages show such a setting as not available
//! through `SETTINGS_FEATURES`; everything else needs a reader. In the same way
//! an action that no view sends is a function without a button.
//!
//! shortcut: this searches the sources by name, so a reader without any effect
//! passes; the end-to-end test of a feature has to prove that part.
#![forbid(unsafe_code)]

use std::collections::{BTreeSet, HashMap};
use std::path::{Path, PathBuf};

fn rust_files(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).unwrap().flatten() {
        let path = entry.path();
        if path.is_dir() {
            rust_files(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn sources(dir: &Path) -> Vec<(String, String)> {
    let mut files = Vec::new();
    rust_files(dir, &mut files);
    files
        .into_iter()
        .map(|path| {
            let text = std::fs::read_to_string(&path).unwrap();
            // `mod name;` has its code in another file, so the file goes on.
            let tests = text.match_indices("#[cfg(test)]\nmod ").find(|(at, _)| {
                let module = text[*at..].lines().nth(1);
                module.is_some_and(|line| line.ends_with('{'))
            });
            let code = text[..tests.map_or(text.len(), |(at, _)| at)].to_owned();
            (path.to_string_lossy().replace('\\', "/"), code)
        })
        .collect()
}

fn words(code: &str) -> impl Iterator<Item = &str> {
    code.split(|c: char| !(c.is_alphanumeric() || c == '_'))
        .filter(|w| !w.is_empty())
}

/// The functions of a file with their text, up to the next function.
fn functions(code: &str) -> Vec<(&str, &str)> {
    let starts: Vec<usize> = code
        .match_indices("fn ")
        .map(|(at, _)| at)
        .filter(|at| code[..*at].ends_with([' ', '\n']))
        .collect();
    let ends = starts.iter().skip(1).copied().chain([code.len()]);
    let parts = starts.iter().zip(ends);
    parts
        .map(|(from, to)| {
            let text = &code[from + 3..to];
            (words(text).next().unwrap_or(""), text)
        })
        .collect()
}

/// The text of a file without the functions that nothing outside it reaches.
fn reachable_code(code: &str, elsewhere: impl Fn(&str) -> bool) -> String {
    let all = functions(code);
    let uses: Vec<BTreeSet<&str>> = all
        .iter()
        .map(|(_, t)| words(t).skip(1).collect())
        .collect();
    let mut live = Vec::new();
    for (i, (name, text)) in all.iter().enumerate() {
        // The library that owns a trait calls its functions.
        let before = &code[..text.as_ptr() as usize - code.as_ptr() as usize];
        let block = before.rfind("\nimpl").map_or("", |at| &before[at + 1..]);
        let in_trait = block.lines().next().unwrap_or("").contains(" for ");
        if in_trait || elsewhere(name) {
            live.push(i);
        }
    }
    let mut next = 0;
    while next < live.len() {
        let calls = &uses[live[next]];
        for (i, (name, _)) in all.iter().enumerate() {
            if calls.contains(name) && !live.contains(&i) {
                live.push(i);
            }
        }
        next += 1;
    }
    live.iter().map(|i| all[*i].1).collect()
}

/// `.field` as a value, not as the target of an assignment.
fn reads(code: &str, field: &str) -> bool {
    let needle = format!(".{field}");
    code.match_indices(&needle).any(|(at, _)| {
        let rest = &code[at + needle.len()..];
        if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            return false;
        }
        let rest = rest.trim_start();
        !rest.starts_with('=') || rest.starts_with("==")
    })
}

/// `name: false,` of the feature registry.
fn switched_off(line: &str) -> Option<&str> {
    line.strip_prefix("    ")?.strip_suffix(": false,")
}

/// The rows of a page, each with the feature that has to be available for it.
fn rows(code: &str) -> Vec<(Option<&str>, &str)> {
    let feature = |text: &str| {
        let at = text.find("SETTINGS_FEATURES.")? + "SETTINGS_FEATURES.".len();
        let start = text.as_ptr() as usize - code.as_ptr() as usize + at;
        words(&code[start..]).next()
    };
    let whole_page = code
        .split("let avail = ")
        .nth(1)
        .and_then(|rest| feature(rest.lines().next()?));
    let render = code.find("fn render").map_or("", |at| &code[at..]);
    render
        .split("setting_row")
        .skip(1)
        .map(|row| {
            let own = feature(row).filter(|_| row.starts_with("_gated"));
            let page = whole_page.filter(|_| words(row).any(|w| w == "avail"));
            (own.or(page), row)
        })
        .collect()
}

/// Whether a row can change the setting; the preview of a page only shows it.
fn changes(row: &str, field: &str) -> bool {
    let name = format!(".{field}");
    row.match_indices(&name).any(|(at, _)| {
        let rest = &row[at + name.len()..];
        if rest.starts_with(|c: char| c.is_alphanumeric() || c == '_') {
            return false;
        }
        row[..at].ends_with("&mut s") || rest.starts_with(" = ")
    })
}

#[test]
fn every_available_setting_is_read_somewhere() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let manifest =
        std::fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("Cargo.toml")).unwrap();
    let settings = std::fs::read_to_string(crates.join("noxa-client/src/settings.rs")).unwrap();
    let body = settings.split("pub struct Settings {").nth(1).unwrap();
    let fields = body
        .split("\n}")
        .next()
        .unwrap()
        .lines()
        .filter_map(|l| l.trim().strip_prefix("pub ")?.split_once(':'))
        .map(|(name, _)| name);

    let pages = sources(&crates.join("noxa-ui/src/views/modals/settings"));
    let mut readers = sources(&crates.join("noxa-cmd-client/src"));
    // A reader in a crate the client does not use reads nothing.
    for name in [
        "noxa-ui",
        "noxa-client",
        "noxa-client-audio",
        "noxa-client-video",
        "noxa-client-media",
        "noxa-client-updater",
        "noxa-client-win32",
    ] {
        if manifest.contains(&format!("\n{name} = ")) {
            readers.extend(sources(&crates.join(name).join("src")));
        }
    }
    readers.retain(|(path, _)| {
        // These only store them; the one of the sound engine hands them on.
        let stores = path.ends_with("/settings.rs") && !path.contains("/noxa-client-audio/");
        !path.contains("/views/modals/settings/") && !stores
    });

    let mut files_with: HashMap<String, usize> = HashMap::new();
    for (_, code) in &readers {
        for word in words(code).collect::<BTreeSet<_>>() {
            *files_with.entry(word.to_owned()).or_default() += 1;
        }
    }
    let readers: Vec<String> = readers
        .iter()
        .map(|(_, code)| {
            // `main` has no caller.
            reachable_code(code, |name| name == "main" || files_with[name] > 1)
        })
        .collect();

    let found: BTreeSet<&str> = fields
        // Bookkeeping of the save itself, not a setting.
        .filter(|f| *f != "settings_base")
        // The page itself obeys them: they limit the position it saves.
        .filter(|f| !["gaming_overlay_avoid_zones", "gaming_overlay_game_ui"].contains(f))
        .filter(|f| {
            pages
                .iter()
                .any(|(_, code)| code.contains(&format!(".{f}")))
        })
        .filter(|f| !readers.iter().any(|code| reads(code, f)))
        .collect();
    let off: BTreeSet<&str> = pages
        .iter()
        .flat_map(|(_, code)| code.lines())
        .filter_map(switched_off)
        .collect();
    assert!(
        !off.is_empty() || found.is_empty(),
        "no registry of unavailable settings"
    );
    let shown: Vec<_> = found
        .iter()
        .filter(|field| {
            let mut rows = pages.iter().flat_map(|(_, code)| rows(code));
            rows.any(|(feature, row)| {
                changes(row, field) && !feature.is_some_and(|f| off.contains(f))
            })
        })
        .collect();
    assert!(
        shown.is_empty(),
        "can be changed on a page, but nothing that runs reads them: {shown:?}"
    );
}

const MIC_CHECK: &str = "agy; the microphone test page offers only start and stop";

/// Actions the client can do but no view offers, each with its owner.
const WITHOUT_CONTROL: [(&str, &str); 9] = [
    (
        "ApplyTheme",
        "nobody; the settings page saves the theme instead",
    ),
    ("CalibrateMic", MIC_CHECK),
    ("PlayMicSample", MIC_CHECK),
    ("RecordMicSample", MIC_CHECK),
    ("RefreshDevices", MIC_CHECK),
    ("SetMicLoopback", MIC_CHECK),
    ("SetStatus", "nobody"),
    ("SetWhisper", "nobody; the server refuses whispering"),
    (
        "StopScreenShare",
        "nobody; the button sends ToggleScreenShare",
    ),
];

#[test]
fn every_action_has_a_control() {
    let crates = Path::new(env!("CARGO_MANIFEST_DIR")).parent().unwrap();
    let (model, views): (Vec<_>, Vec<_>) = sources(&crates.join("noxa-ui/src"))
        .into_iter()
        .partition(|(path, _)| path.contains("/model/") || path.ends_with("_model.rs"));
    let mut without = BTreeSet::new();
    for kind in ["UiAction", "ChatToolAction", "VoiceAction"] {
        let start = format!("pub enum {kind} {{");
        let body = model
            .iter()
            .find_map(|(_, code)| code.split_once(&start))
            .unwrap()
            .1;
        let body = body.split("\n}").next().unwrap();
        let named = format!("{kind}::");
        let sent: BTreeSet<&str> = views
            .iter()
            .flat_map(|(_, code)| code.split(&named).skip(1))
            .filter_map(|rest| words(rest).next())
            .collect();
        let variants = body
            .lines()
            .filter_map(|l| l.strip_prefix("    "))
            .filter(|l| l.starts_with(|c: char| c.is_ascii_uppercase()))
            .filter_map(|l| words(l).next());
        without.extend(variants.filter(|v| !sent.contains(v)));
    }
    let known: BTreeSet<&str> = WITHOUT_CONTROL.iter().map(|(name, _)| *name).collect();
    assert_eq!(
        without, known,
        "left: actions without a control; right: the known ones. Add a control, \
         or take one that has a control now out of the list"
    );
}
