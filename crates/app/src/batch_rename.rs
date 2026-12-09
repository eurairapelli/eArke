//! Batch rename rules: find and replace (plain or regular), a format with placeholders, and
//! numbering, turned into a preview and the renames to run.

use std::path::{Path, PathBuf};

#[cfg(test)]
use std::time::SystemTime;

use rust_i18n::t;
use serde::{Deserialize, Serialize};

#[cfg(test)]
use crate::platform::sys;

/// A saved batch rename rule (Settings › Batch rename presets).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct RenamePreset {
    pub(crate) name: String,
    pub(crate) find: String,
    pub(crate) replace: String,
    pub(crate) regex: bool,
    pub(crate) format: String,
    pub(crate) start: u64,
    pub(crate) digits: u32,
}

impl RenamePreset {
    /// The rule with `format` as the default when it was left empty.
    pub(crate) fn rule(&self) -> Rule {
        Rule {
            find: self.find.clone(),
            replace: self.replace.clone(),
            regex: self.regex,
            format: if self.format.is_empty() {
                "{name}".to_owned()
            } else {
                self.format.clone()
            },
            start: self.start.max(1),
            digits: self.digits.clamp(1, 9),
        }
    }
}

/// The fields of a batch rename, as the dialog has them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Rule {
    pub(crate) find: String,
    pub(crate) replace: String,
    pub(crate) regex: bool,
    pub(crate) format: String,
    pub(crate) start: u64,
    pub(crate) digits: u32,
}

impl Default for Rule {
    fn default() -> Self {
        Self {
            find: String::new(),
            replace: String::new(),
            regex: false,
            format: "{name}".to_owned(),
            start: 1,
            digits: 2,
        }
    }
}

/// One item to rename.
pub(crate) struct Item {
    pub(crate) path: PathBuf,
    pub(crate) name: String,
    pub(crate) is_dir: bool,
    /// The day `{date}` uses: the file's own (EXIF, ID3) when known, else its modified time. Both
    /// in local time, as `(year, month, day)`.
    pub(crate) date: Option<(i32, u32, u32)>,
}

/// One item's old and new names, with why the new one can't be used.
pub(crate) struct Planned {
    pub(crate) path: PathBuf,
    pub(crate) old: String,
    pub(crate) new: String,
    pub(crate) problem: Option<String>,
}

impl Planned {
    pub(crate) fn changes(&self) -> bool {
        self.problem.is_none() && self.new != self.old
    }
}

/// The names in the folder before the rename, lowercased.
pub(crate) fn taken(items: &[Item], all: &[String]) -> std::collections::HashSet<String> {
    let renaming: std::collections::HashSet<String> =
        items.iter().map(|item| item.name.to_lowercase()).collect();
    all.iter()
        .filter(|name| !renaming.contains(&name.to_lowercase()))
        .map(|name| name.to_lowercase())
        .collect()
}

/// Plans the new names for `items` in order, numbering `{n}` from the rule's start. `taken` is
/// the folder's other names (lowercased), which a new name must not use.
pub(crate) fn plan(
    items: &[Item],
    rule: &Rule,
    taken: &std::collections::HashSet<String>,
) -> Vec<Planned> {
    let regex = if rule.regex && !rule.find.is_empty() {
        match regex::Regex::new(&rule.find) {
            Ok(regex) => Some(regex),
            Err(error) => {
                return items
                    .iter()
                    .map(|item| Planned {
                        path: item.path.clone(),
                        old: item.name.clone(),
                        new: item.name.clone(),
                        problem: Some(
                            t!("batch.bad_regex", error = error.to_string()).into_owned(),
                        ),
                    })
                    .collect();
            }
        }
    } else {
        None
    };
    let mut planned: Vec<Planned> = Vec::with_capacity(items.len());
    let mut planned_names: std::collections::HashSet<String> = std::collections::HashSet::new();
    for (ix, item) in items.iter().enumerate() {
        let (stem, ext) = if item.is_dir {
            (item.name.as_str(), "")
        } else {
            split_extension(&item.name)
        };
        let edited = match &regex {
            Some(regex) => regex.replace_all(stem, rule.replace.as_str()).into_owned(),
            None if rule.find.is_empty() => stem.to_owned(),
            None => stem.replace(&rule.find, &rule.replace),
        };
        let number = rule.start.saturating_add(ix as u64);
        let date = item.date.map_or_else(String::new, |(year, month, day)| {
            format!("{year:04}-{month:02}-{day:02}")
        });
        let mut text = String::with_capacity(rule.format.len() + edited.len());
        let mut rest = rule.format.as_str();
        let mut problem = None;
        while let Some(open) = rest.find('{') {
            text.push_str(&rest[..open]);
            let after = &rest[open + 1..];
            let Some(close) = after.find('}') else {
                problem = Some(t!("batch.unknown_token", token = &rest[open..]).into_owned());
                break;
            };
            let placeholder = &after[..close];
            match placeholder {
                "name" => text.push_str(&edited),
                "ext" => text.push_str(ext),
                "n" => {
                    let padded = format!("{number:0width$}", width = rule.digits as usize);
                    text.push_str(&padded);
                }
                "date" => text.push_str(&date),
                other => {
                    problem = Some(
                        t!("batch.unknown_token", token = format!("{{{other}}}")).into_owned(),
                    );
                    break;
                }
            }
            rest = &after[close + 1..];
        }
        if problem.is_none() {
            text.push_str(rest);
            // Without `{ext}` the extension stays on, as it does in an Explorer rename.
            if !item.is_dir && !rule.format.contains("{ext}") && !ext.is_empty() {
                text.push('.');
                text.push_str(ext);
            }
        }
        if problem.is_none() {
            problem = arke_core::path::validate_file_name(&text)
                .err()
                .map(|error| error.to_string());
        }
        if problem.is_none() {
            let key = text.to_lowercase();
            if taken.contains(&key) || !planned_names.insert(key) {
                problem = Some(t!("batch.taken", name = text).into_owned());
            }
        }
        planned.push(Planned {
            path: item.path.clone(),
            old: item.name.clone(),
            new: if problem.is_some() {
                item.name.clone()
            } else {
                text
            },
            problem,
        });
    }
    planned
}

/// The day a picture's EXIF says it was taken, or an audio file's ID3 recording date. `None`
/// when the file has neither, or isn't one this reads. Background thread (it opens the file).
pub(crate) fn embedded_date(path: &Path) -> Option<(i32, u32, u32)> {
    let ext = path.extension()?.to_str()?.to_ascii_lowercase();
    if matches!(
        ext.as_str(),
        "jpg"
            | "jpeg"
            | "jpe"
            | "png"
            | "webp"
            | "tif"
            | "tiff"
            | "heic"
            | "heif"
            | "avif"
            | "cr2"
            | "cr3"
            | "nef"
            | "arw"
            | "raf"
            | "dng"
            | "orf"
            | "rw2"
    ) && let Ok(file) = std::fs::File::open(path)
        && let Some(header) = arke_formats::photo_header::read(&mut std::io::BufReader::new(file))
        && let Some(taken) = header.taken
    {
        return Some((
            i32::from(taken.year),
            u32::from(taken.month),
            u32::from(taken.day),
        ));
    }
    if matches!(ext.as_str(), "mp3" | "wav" | "aif" | "aiff" | "aifc")
        && let Ok(tag) = id3::Tag::read_from_path(path)
    {
        use id3::TagLike as _;
        if let Some(timestamp) = tag.date_recorded() {
            return Some((
                timestamp.year,
                u32::from(timestamp.month.unwrap_or(1)),
                u32::from(timestamp.day.unwrap_or(1)),
            ));
        }
    }
    None
}

/// A name split at its last dot, unless the dot starts it (".gitignore") or ends it.
fn split_extension(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(at) if at > 0 && at + 1 < name.len() => (&name[..at], &name[at + 1..]),
        _ => (name, ""),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    fn item(name: &str, modified: Option<std::time::SystemTime>, is_dir: bool) -> Item {
        Item {
            path: PathBuf::from(name),
            name: name.to_owned(),
            is_dir,
            date: modified.and_then(sys::local_date),
        }
    }

    fn planned(items: &[Item], rule: &Rule) -> Vec<(String, String, Option<String>)> {
        plan(items, rule, &HashSet::new())
            .into_iter()
            .map(|plan| (plan.old, plan.new, plan.problem))
            .collect()
    }

    #[test]
    fn find_replace_and_numbering_keep_extensions() {
        let items = [
            item("IMG_1.jpg", None, false),
            item("IMG_2.jpg", None, false),
        ];
        let rule = Rule {
            find: "IMG".into(),
            replace: "Photo".into(),
            format: "{name}-{n}".into(),
            start: 7,
            digits: 3,
            ..Rule::default()
        };
        let out = planned(&items, &rule);
        assert_eq!(out[0].1, "Photo_1-007.jpg");
        assert_eq!(out[1].1, "Photo_2-008.jpg");
        assert!(out.iter().all(|(_, _, problem)| problem.is_none()));
    }

    #[test]
    fn ext_token_replaces_the_extension() {
        let items = [item("a.txt", None, false)];
        let rule = Rule {
            format: "{n}.{ext}".into(),
            digits: 2,
            ..Rule::default()
        };
        assert_eq!(planned(&items, &rule)[0].1, "01.txt");
    }

    #[test]
    fn regex_groups_and_unknown_tokens() {
        let items = [item("2024-05-01.jpg", None, false)];
        let rule = Rule {
            find: r"(\d+)-(\d+)-(\d+)".into(),
            replace: "$3.$2.$1".into(),
            regex: true,
            format: "{name}".into(),
            ..Rule::default()
        };
        assert_eq!(planned(&items, &rule)[0].1, "01.05.2024.jpg");

        let bad = Rule {
            format: "{nope}".into(),
            ..Rule::default()
        };
        assert!(planned(&items, &bad)[0].2.is_some());
    }

    #[test]
    fn dates_come_from_the_modified_time() {
        let time = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(1_767_325_245);
        let items = [item("a.jpg", Some(time), false)];
        let rule = Rule {
            format: "{date}_{name}".into(),
            ..Rule::default()
        };
        let out = planned(&items, &rule);
        assert!(out[0].1.ends_with("_a.jpg"), "{}", out[0].1);
        // A local date around the New Year is still a date, not an error.
        assert!(out[0].1.starts_with("202"), "{}", out[0].1);
    }

    #[test]
    fn id3_recording_date_is_used() {
        use id3::TagLike as _;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("a.mp3");
        std::fs::write(&path, b"").unwrap();
        let mut tag = id3::Tag::new();
        tag.set_date_recorded(id3::Timestamp {
            year: 2024,
            month: Some(5),
            day: Some(6),
            hour: None,
            minute: None,
            second: None,
        });
        tag.write_to_path(&path, id3::Version::Id3v24).unwrap();
        assert_eq!(embedded_date(&path), Some((2024, 5, 6)));
        // A file with neither EXIF nor ID3 has no date of its own.
        let plain = dir.path().join("a.txt");
        std::fs::write(&plain, b"text").unwrap();
        assert_eq!(embedded_date(&plain), None);
    }

    #[test]
    fn a_name_taken_or_wanted_twice_is_refused() {
        let items = [item("a.txt", None, false), item("b.txt", None, false)];
        let rule = Rule {
            format: "same".into(),
            ..Rule::default()
        };
        let out = planned(&items, &rule);
        assert!(out[0].2.is_none(), "{out:?}");
        assert!(out[1].2.is_some(), "{out:?}");
    }
}
