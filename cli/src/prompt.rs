//! Deciding which Navidrome playlist a sync writes to, and in which mode.
//!
//! The decision logic takes its input and output as `BufRead` and `Write`, so
//! tests can script a conversation without a terminal.

use crate::navidrome::PlaylistInfo;
use anyhow::{anyhow, bail, Result};
use jspf_sync_core::playlist_sync::SyncMode;
use std::io::{BufRead, Write};

/// Where the synced tracks go.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Destination {
    /// A new playlist with this name.
    New { name: String },
    /// An existing Navidrome playlist, updated according to the mode.
    Existing { id: String, name: String },
}

/// The outcome of the questions: a destination and, for existing playlists, a mode.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub dest: Destination,
    pub mode: SyncMode,
}

impl Decision {
    /// One line saying what the sync will do.
    pub fn describe(&self) -> String {
        match &self.dest {
            Destination::New { name } => format!("Will create a new playlist '{name}'."),
            Destination::Existing { id, name } => {
                format!(
                    "Will update playlist '{name}' (id {id}), mode: {}.",
                    self.mode.as_str()
                )
            }
        }
    }
}

/// Answers already given on the command line. Anything set here isn't asked.
#[derive(Debug, Clone, Default)]
pub struct Flags {
    pub mode: Option<SyncMode>,
    pub playlist_id: Option<String>,
    pub new: bool,
}

/// Everything `decide` needs to know about the situation.
pub struct Context<'a> {
    /// Playlist name from `--name`, the JSPF title or the file name.
    pub target_name: &'a str,
    /// The user's Navidrome playlists.
    pub existing: &'a [PlaylistInfo],
    pub flags: &'a Flags,
    /// Why two-way can't be used, if it can't.
    pub two_way_blocked: Option<&'a str>,
    /// False when stdin isn't a terminal or this is a dry run: nothing is asked.
    pub interactive: bool,
}

/// Find a playlist by name, ignoring case and surrounding spaces. An exact
/// match wins over a case-insensitive one.
pub fn find_by_name<'a>(existing: &'a [PlaylistInfo], name: &str) -> Option<&'a PlaylistInfo> {
    let want = name.trim();
    existing.iter().find(|p| p.name.trim() == want).or_else(|| {
        existing
            .iter()
            .find(|p| p.name.trim().to_lowercase() == want.to_lowercase())
    })
}

/// Ask a numbered question. Enter (or end of input) takes `default`, which is
/// an index into `options`. Invalid answers are asked again.
pub fn ask_choice(
    input: &mut impl BufRead,
    out: &mut impl Write,
    question: &str,
    options: &[String],
    default: usize,
) -> Result<usize> {
    writeln!(out, "{question}")?;
    for (i, o) in options.iter().enumerate() {
        writeln!(out, "  {}) {o}", i + 1)?;
    }
    loop {
        write!(out, "Choice [{}]: ", default + 1)?;
        out.flush()?;
        let mut line = String::new();
        if input.read_line(&mut line)? == 0 {
            writeln!(out)?;
            return Ok(default);
        }
        let answer = line.trim();
        if answer.is_empty() {
            return Ok(default);
        }
        match answer.parse::<usize>() {
            Ok(n) if (1..=options.len()).contains(&n) => return Ok(n - 1),
            _ => writeln!(out, "Please enter a number from 1 to {}.", options.len())?,
        }
    }
}

/// What the user said about a possible match.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SameSongAnswer {
    /// This library song (by id) is the track.
    Same(String),
    /// None of them; download the track.
    Download,
    /// Don't decide now; hold the track and ask again next sync.
    Skip,
}

/// Ask whether one of `candidates` (library songs that look like `label`
/// but aren't a sure match) is the track. Enter or end of input skips.
pub fn ask_same_song(
    input: &mut impl BufRead,
    out: &mut impl Write,
    label: &str,
    candidates: &[crate::decisions::Candidate],
) -> Result<SameSongAnswer> {
    let mut options: Vec<String> = candidates
        .iter()
        .map(|c| format!("Yes, it's {}", c.label()))
        .collect();
    options.push("No, download it".into());
    options.push("Skip for now (ask again next sync)".into());
    let q = format!("Possible match in your library for '{label}':");
    let skip = options.len() - 1;
    let i = ask_choice(input, out, &q, &options, skip)?;
    Ok(match i {
        i if i < candidates.len() => SameSongAnswer::Same(candidates[i].id.clone()),
        i if i == skip => SameSongAnswer::Skip,
        _ => SameSongAnswer::Download,
    })
}

/// Ask for free text. Enter (or end of input) takes `default`.
pub fn ask_text(
    input: &mut impl BufRead,
    out: &mut impl Write,
    question: &str,
    default: &str,
) -> Result<String> {
    write!(out, "{question} [{default}]: ")?;
    out.flush()?;
    let mut line = String::new();
    if input.read_line(&mut line)? == 0 {
        writeln!(out)?;
        return Ok(default.to_string());
    }
    let answer = line.trim();
    Ok(if answer.is_empty() {
        default.to_string()
    } else {
        answer.to_string()
    })
}

/// Pick the sync mode for an existing playlist: the flag if given, the
/// default (one-way) when nothing can be asked, otherwise a prompt. Two-way is
/// only offered when it can work.
fn choose_mode(ctx: &Context, input: &mut impl BufRead, out: &mut impl Write) -> Result<SyncMode> {
    if let Some(mode) = ctx.flags.mode {
        if mode == SyncMode::TwoWay {
            if let Some(why) = ctx.two_way_blocked {
                bail!("--mode two-way isn't available: {why}");
            }
        }
        return Ok(mode);
    }
    if !ctx.interactive {
        return Ok(SyncMode::OneWay);
    }
    let modes: Vec<SyncMode> = SyncMode::ALL
        .into_iter()
        .filter(|m| *m != SyncMode::TwoWay || ctx.two_way_blocked.is_none())
        .collect();
    if let Some(why) = ctx.two_way_blocked {
        writeln!(out, "Two-way sync isn't offered: {why}")?;
    }
    let labels: Vec<String> = modes.iter().map(|m| m.describe().to_string()).collect();
    let i = ask_choice(input, out, "How should the playlist be synced?", &labels, 0)?;
    Ok(modes[i])
}

/// Ask which of the existing playlists to update.
fn pick_existing<'a>(
    ctx: &Context<'a>,
    input: &mut impl BufRead,
    out: &mut impl Write,
) -> Result<&'a PlaylistInfo> {
    let labels: Vec<String> = ctx
        .existing
        .iter()
        .map(|p| match p.song_count {
            Some(n) => format!("{} ({n} songs)", p.name),
            None => p.name.clone(),
        })
        .collect();
    let i = ask_choice(input, out, "Which playlist should be updated?", &labels, 0)?;
    Ok(&ctx.existing[i])
}

/// Work out what the sync should do, asking only what the flags and the
/// situation leave open. Without a terminal it falls back to updating the
/// playlist with the matching name (or creating it), one-way.
pub fn decide(ctx: &Context, input: &mut impl BufRead, out: &mut impl Write) -> Result<Decision> {
    let new = |name: &str| Decision {
        dest: Destination::New {
            name: name.to_string(),
        },
        mode: SyncMode::OneWay,
    };
    let existing = |p: &PlaylistInfo, mode| Decision {
        dest: Destination::Existing {
            id: p.id.clone(),
            name: p.name.clone(),
        },
        mode,
    };

    if ctx.flags.new {
        return Ok(new(ctx.target_name));
    }
    if let Some(id) = &ctx.flags.playlist_id {
        let p = ctx
            .existing
            .iter()
            .find(|p| &p.id == id)
            .ok_or_else(|| anyhow!("--playlist-id {id}: no such playlist in Navidrome"))?;
        let mode = choose_mode(ctx, input, out)?;
        return Ok(existing(p, mode));
    }

    match find_by_name(ctx.existing, ctx.target_name) {
        Some(p) => {
            if ctx.interactive {
                let options = vec![
                    format!("Update the existing playlist '{}'", p.name),
                    "Create a new playlist".to_string(),
                ];
                let q = format!("A playlist named '{}' already exists.", ctx.target_name);
                if ask_choice(input, out, &q, &options, 0)? == 1 {
                    let name = ask_text(input, out, "Name for the new playlist", ctx.target_name)?;
                    return Ok(new(&name));
                }
            }
            let mode = choose_mode(ctx, input, out)?;
            Ok(existing(p, mode))
        }
        None => {
            if ctx.interactive && !ctx.existing.is_empty() {
                let options = vec![
                    format!("Create a new playlist '{}'", ctx.target_name),
                    "Update one of the existing playlists instead".to_string(),
                ];
                let q = format!("No playlist named '{}' exists.", ctx.target_name);
                if ask_choice(input, out, &q, &options, 0)? == 1 {
                    let p = pick_existing(ctx, input, out)?;
                    let mode = choose_mode(ctx, input, out)?;
                    return Ok(existing(p, mode));
                }
            }
            Ok(new(ctx.target_name))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pl(id: &str, name: &str) -> PlaylistInfo {
        PlaylistInfo {
            id: id.into(),
            name: name.into(),
            song_count: Some(3),
            readonly: false,
            owner: None,
        }
    }

    fn run(ctx: &Context, answers: &str) -> (Result<Decision>, String) {
        let mut out = Vec::new();
        let d = decide(ctx, &mut answers.as_bytes(), &mut out);
        (d, String::from_utf8(out).unwrap())
    }

    fn ctx<'a>(existing: &'a [PlaylistInfo], flags: &'a Flags, interactive: bool) -> Context<'a> {
        Context {
            target_name: "Mix",
            existing,
            flags,
            two_way_blocked: Some("no token"),
            interactive,
        }
    }

    #[test]
    fn name_match_ignores_case_and_spaces() {
        let lists = [pl("1", "mix"), pl("2", " Mix ")];
        assert_eq!(find_by_name(&lists, "Mix").unwrap().id, "2");
        assert_eq!(find_by_name(&lists, " MIX").unwrap().id, "1");
        assert!(find_by_name(&lists, "Other").is_none());
    }

    #[test]
    fn same_song_answers() {
        use crate::decisions::Candidate;
        let c = |id: &str| Candidate {
            id: id.into(),
            artist: Some("A".into()),
            title: "T".into(),
            album: None,
            duration: None,
        };
        let cands = [c("s1"), c("s2")];
        let ask = |answers: &str| {
            let mut out = Vec::new();
            let a = ask_same_song(&mut answers.as_bytes(), &mut out, "A - T", &cands).unwrap();
            (a, String::from_utf8(out).unwrap())
        };
        assert_eq!(ask("2\n").0, SameSongAnswer::Same("s2".into()));
        assert_eq!(ask("3\n").0, SameSongAnswer::Download);
        assert_eq!(ask("4\n").0, SameSongAnswer::Skip);
        assert_eq!(ask("\n").0, SameSongAnswer::Skip, "Enter skips");
        assert_eq!(ask("").0, SameSongAnswer::Skip, "end of input skips");
        let (a, text) = ask("7\n1\n");
        assert_eq!(a, SameSongAnswer::Same("s1".into()));
        assert!(text.contains("Please enter a number from 1 to 4."));
        assert!(text.contains("Possible match in your library for 'A - T'"));
    }

    #[test]
    fn choice_defaults_retries_and_survives_eof() {
        let opts = vec!["a".to_string(), "b".to_string()];
        let mut out = Vec::new();
        assert_eq!(
            ask_choice(&mut "\n".as_bytes(), &mut out, "q", &opts, 0).unwrap(),
            0
        );
        assert_eq!(
            ask_choice(&mut "9\nx\n2\n".as_bytes(), &mut out, "q", &opts, 0).unwrap(),
            1
        );
        assert_eq!(
            ask_choice(&mut "".as_bytes(), &mut out, "q", &opts, 1).unwrap(),
            1
        );
        assert!(String::from_utf8(out)
            .unwrap()
            .contains("Please enter a number from 1 to 2."));
    }

    #[test]
    fn enter_updates_existing_one_way() {
        let lists = [pl("p1", "mix")];
        let flags = Flags::default();
        let (d, out) = run(&ctx(&lists, &flags, true), "\n\n");
        let d = d.unwrap();
        assert_eq!(
            d.dest,
            Destination::Existing {
                id: "p1".into(),
                name: "mix".into()
            }
        );
        assert_eq!(d.mode, SyncMode::OneWay);
        assert!(out.contains("Two-way sync isn't offered: no token"));
        assert!(!out.contains("Two-way:"));
    }

    #[test]
    fn two_way_is_offered_when_possible() {
        let lists = [pl("p1", "Mix")];
        let flags = Flags::default();
        let mut c = ctx(&lists, &flags, true);
        c.two_way_blocked = None;
        let (d, _) = run(&c, "1\n4\n");
        assert_eq!(d.unwrap().mode, SyncMode::TwoWay);
    }

    #[test]
    fn existing_can_become_a_new_playlist() {
        let lists = [pl("p1", "Mix")];
        let flags = Flags::default();
        let (d, _) = run(&ctx(&lists, &flags, true), "2\nMix 2\n");
        assert_eq!(
            d.unwrap().dest,
            Destination::New {
                name: "Mix 2".into()
            }
        );
        let (d, _) = run(&ctx(&lists, &flags, true), "2\n\n");
        assert_eq!(d.unwrap().dest, Destination::New { name: "Mix".into() });
    }

    #[test]
    fn no_match_creates_or_picks_existing() {
        let lists = [pl("a", "One"), pl("b", "Two")];
        let flags = Flags::default();
        let (d, _) = run(&ctx(&lists, &flags, true), "\n");
        assert_eq!(d.unwrap().dest, Destination::New { name: "Mix".into() });
        let (d, out) = run(&ctx(&lists, &flags, true), "2\n2\n3\n");
        let d = d.unwrap();
        assert_eq!(
            d.dest,
            Destination::Existing {
                id: "b".into(),
                name: "Two".into()
            }
        );
        assert_eq!(d.mode, SyncMode::RemoveOnly);
        assert!(out.contains("Two (3 songs)"));
    }

    #[test]
    fn flags_answer_without_asking() {
        let lists = [pl("p1", "Mix")];
        let flags = Flags {
            mode: Some(SyncMode::AddOnly),
            playlist_id: Some("p1".into()),
            new: false,
        };
        let (d, out) = run(&ctx(&lists, &flags, true), "");
        assert_eq!(d.unwrap().mode, SyncMode::AddOnly);
        assert!(out.is_empty());

        let flags = Flags {
            new: true,
            ..Flags::default()
        };
        let (d, out) = run(&ctx(&lists, &flags, true), "");
        assert_eq!(d.unwrap().dest, Destination::New { name: "Mix".into() });
        assert!(out.is_empty());
    }

    #[test]
    fn bad_flags_are_errors() {
        let lists = [pl("p1", "Mix")];
        let flags = Flags {
            playlist_id: Some("nope".into()),
            ..Flags::default()
        };
        assert!(run(&ctx(&lists, &flags, false), "")
            .0
            .unwrap_err()
            .to_string()
            .contains("no such playlist"));
        let flags = Flags {
            mode: Some(SyncMode::TwoWay),
            ..Flags::default()
        };
        assert!(run(&ctx(&lists, &flags, false), "")
            .0
            .unwrap_err()
            .to_string()
            .contains("no token"));
    }

    #[test]
    fn non_interactive_keeps_todays_behavior() {
        let lists = [pl("p1", "mix")];
        let flags = Flags::default();
        let (d, out) = run(&ctx(&lists, &flags, false), "");
        let d = d.unwrap();
        assert_eq!(
            d.dest,
            Destination::Existing {
                id: "p1".into(),
                name: "mix".into()
            }
        );
        assert_eq!(d.mode, SyncMode::OneWay);
        assert!(out.is_empty());
        let (d, _) = run(&ctx(&[], &flags, false), "");
        assert_eq!(d.unwrap().dest, Destination::New { name: "Mix".into() });
    }
}
