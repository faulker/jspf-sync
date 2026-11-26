//! Decides whether a library song is the track a playlist asks for.

use crate::jspf::WantedTrack;
use crate::navidrome::Song;

/// Minimum score for a song to count as a match.
pub const MATCH_THRESHOLD: u32 = 60;

/// Words in a bracketed or dash-suffixed part of a title that mark it as a
/// re-release label rather than a different recording.
const NOISE_WORDS: &[&str] = &[
    "remaster",
    "remastered",
    "feat",
    "featuring",
    "ft",
    "with",
    "mono",
    "stereo",
];

/// Map characters that look like ASCII dashes, quotes or spaces (MusicBrainz
/// writes "alt‐J" with U+2010, "Guns N’ Roses" with U+2019) to the plain
/// ASCII ones, and drop zero-width characters. Accents are left alone.
pub fn fold_lookalikes(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        match c {
            '\u{2010}'..='\u{2015}' | '\u{2212}' | '\u{FE58}' | '\u{FE63}' | '\u{FF0D}' => {
                out.push('-')
            }
            '\u{2018}'..='\u{201B}' | '\u{2032}' | '\u{FF07}' => out.push('\''),
            '\u{201C}'..='\u{201F}' | '\u{2033}' | '\u{FF02}' => out.push('"'),
            '\u{00A0}' | '\u{2000}'..='\u{200A}' | '\u{202F}' | '\u{205F}' | '\u{3000}' => {
                out.push(' ')
            }
            '\u{200B}'..='\u{200D}' | '\u{2060}' | '\u{FEFF}' => {}
            '\u{2026}' => out.push_str("..."),
            _ => out.push(c),
        }
    }
    out
}

/// Lowercase, fold look-alikes and `&` to `and`, turn punctuation into
/// spaces, collapse whitespace.
pub fn normalize(s: &str) -> String {
    let lowered = fold_lookalikes(s).to_lowercase().replace('&', " and ");
    let cleaned: String = lowered
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    cleaned.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Normalize a title after dropping "(feat. X)", "[Remastered 2011]" and
/// "- 2011 Remaster" style decorations, which libraries and playlists disagree on.
pub fn normalize_title(title: &str) -> String {
    let mut out = String::new();
    let mut depth = 0usize;
    let mut bracket = String::new();
    for c in title.chars() {
        match c {
            '(' | '[' => {
                depth += 1;
                if depth == 1 {
                    bracket.clear();
                    continue;
                }
            }
            ')' | ']' if depth > 0 => {
                depth -= 1;
                if depth == 0 {
                    if !is_noise(&bracket) {
                        out.push(' ');
                        out.push_str(&bracket);
                    }
                    continue;
                }
            }
            _ => {}
        }
        if depth > 0 {
            bracket.push(c);
        } else {
            out.push(c);
        }
    }
    if let Some((head, tail)) = out.rsplit_once(" - ") {
        if is_noise(tail) {
            out = head.to_string();
        }
    }
    normalize(&out)
}

fn is_noise(part: &str) -> bool {
    normalize(part).split(' ').any(|w| NOISE_WORDS.contains(&w))
}

/// Cut an artist credit down to its primary artist, lowercased and with
/// look-alikes folded but otherwise as written ("AC/DC" stays "ac/dc"), for
/// substring queries like beets'.
pub fn primary_artist_raw(artist: &str) -> String {
    let lower = fold_lookalikes(artist).to_lowercase();
    let mut cut = lower.len();
    for sep in [
        " feat. ",
        " feat ",
        " ft. ",
        " featuring ",
        " & ",
        " x ",
        ", ",
        " vs. ",
        "; ",
        " / ",
    ] {
        if let Some(i) = lower.find(sep) {
            cut = cut.min(i);
        }
    }
    lower[..cut].trim().to_string()
}

/// Normalize an artist credit down to its primary artist
/// ("A feat. B", "A & B", "A, B" all become "a").
pub fn primary_artist(artist: &str) -> String {
    normalize(&primary_artist_raw(artist))
}

/// Score how well a library song matches a wanted track (0 means no match).
pub fn score(want: &WantedTrack, song: &Song) -> u32 {
    if let (Some(a), Some(b)) = (&want.mbid, &song.music_brainz_id) {
        if !b.is_empty() && a.eq_ignore_ascii_case(b) {
            return 100;
        }
    }

    let want_title = normalize_title(&want.title);
    let song_title = normalize_title(&song.title);
    let title_points = if want_title == song_title {
        50
    } else if !want_title.is_empty()
        && !song_title.is_empty()
        && (want_title.contains(&song_title) || song_title.contains(&want_title))
    {
        30
    } else {
        return 0;
    };

    let want_artist = primary_artist(&want.artist);
    let song_artist = song
        .artist
        .as_deref()
        .map(primary_artist)
        .unwrap_or_default();
    let full_song_artist = song.artist.as_deref().map(normalize).unwrap_or_default();
    let artist_points = if want_artist == song_artist {
        40
    } else if !want_artist.is_empty() && full_song_artist.contains(&want_artist) {
        25
    } else {
        return 0;
    };

    let duration_points = match (want.duration_secs, song.duration) {
        (Some(a), Some(b)) if a.abs_diff(b) <= 5 => 10,
        (Some(a), Some(b)) if a.abs_diff(b) > 30 => 0,
        _ => 5,
    };

    title_points + artist_points + duration_points
}

/// Words too common to show two artist credits are related.
const FILLER_WORDS: &[&str] = &["the", "and", "a", "of", "feat", "ft"];

/// Whether a song that missed the threshold still looks like the wanted
/// track, so the user should be asked instead of downloading it again. The
/// titles must agree, plus one more hint: the artist credits share a word,
/// the lengths are within 5 seconds, or the albums match.
pub fn is_maybe(want: &WantedTrack, song: &Song) -> bool {
    if score(want, song) >= MATCH_THRESHOLD {
        return false;
    }
    let want_title = normalize_title(&want.title);
    let song_title = normalize_title(&song.title);
    if want_title.is_empty() || song_title.is_empty() {
        return false;
    }
    if want_title != song_title
        && !want_title.contains(&song_title)
        && !song_title.contains(&want_title)
    {
        return false;
    }

    let want_artist = normalize(&want.artist);
    let song_artist = song.artist.as_deref().map(normalize).unwrap_or_default();
    let shares_word = want_artist
        .split(' ')
        .filter(|w| !w.is_empty() && !FILLER_WORDS.contains(w))
        .any(|w| song_artist.split(' ').any(|s| s == w));
    let close_length =
        matches!((want.duration_secs, song.duration), (Some(a), Some(b)) if a.abs_diff(b) <= 5);
    let same_album = match (
        want.album.as_deref().map(normalize),
        song.album.as_deref().map(normalize),
    ) {
        (Some(a), Some(b)) => !a.is_empty() && a == b,
        _ => false,
    };
    shares_word || close_length || same_album
}

/// Pick the best matching song, if any clears the threshold.
pub fn best_match<'a>(want: &WantedTrack, songs: &'a [Song]) -> Option<&'a Song> {
    songs
        .iter()
        .map(|s| (score(want, s), s))
        .filter(|(sc, _)| *sc >= MATCH_THRESHOLD)
        .max_by_key(|(sc, _)| *sc)
        .map(|(_, s)| s)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn want(artist: &str, title: &str, dur: Option<u32>) -> WantedTrack {
        WantedTrack {
            title: title.into(),
            artist: artist.into(),
            album: None,
            duration_secs: dur,
            mbid: None,
        }
    }

    fn song(id: &str, artist: &str, title: &str, dur: Option<u32>) -> Song {
        Song {
            id: id.into(),
            title: title.into(),
            artist: Some(artist.into()),
            album: None,
            duration: dur,
            music_brainz_id: None,
            ..Default::default()
        }
    }

    #[test]
    fn strips_title_decorations() {
        assert_eq!(normalize_title("Heroes (2017 Remaster)"), "heroes");
        assert_eq!(
            normalize_title("Heroes - 2017 Remastered Version"),
            "heroes"
        );
        assert_eq!(
            normalize_title("Get Lucky (feat. Pharrell Williams)"),
            "get lucky"
        );
        assert_eq!(normalize_title("Song [Live]"), "song live");
        assert_eq!(normalize_title("Don't Stop!"), "don t stop");
    }

    #[test]
    fn primary_artist_drops_features() {
        assert_eq!(
            primary_artist("Daft Punk feat. Pharrell Williams"),
            "daft punk"
        );
        assert_eq!(primary_artist("Simon & Garfunkel"), "simon");
        assert_eq!(primary_artist("Beyoncé"), "beyoncé");
    }

    #[test]
    fn exact_match_beats_threshold() {
        let w = want("Daft Punk feat. Pharrell", "Get Lucky", Some(248));
        let s = song(
            "1",
            "Daft Punk",
            "Get Lucky (feat. Pharrell Williams)",
            Some(249),
        );
        assert_eq!(score(&w, &s), 100);
    }

    #[test]
    fn wrong_artist_is_rejected() {
        let w = want("Radiohead", "Creep", None);
        let s = song("1", "Stone Temple Pilots", "Creep", None);
        assert_eq!(score(&w, &s), 0);
    }

    #[test]
    fn duration_breaks_ties() {
        let w = want("Artist", "Song", Some(200));
        let songs = vec![
            song("live", "Artist", "Song", Some(320)),
            song("studio", "Artist", "Song", Some(201)),
        ];
        assert_eq!(best_match(&w, &songs).unwrap().id, "studio");
    }

    #[test]
    fn mbid_wins_outright() {
        let mut w = want("X", "Totally Different", None);
        w.mbid = Some("ABC".into());
        let mut s = song("1", "Y", "Other", None);
        s.music_brainz_id = Some("abc".into());
        assert_eq!(score(&w, &s), 100);
    }

    #[test]
    fn raw_primary_artist_keeps_punctuation() {
        assert_eq!(primary_artist_raw("AC/DC"), "ac/dc");
        assert_eq!(primary_artist_raw("A feat. B"), "a");
        assert_eq!(primary_artist_raw("A & B"), "a");
        assert_eq!(primary_artist("AC/DC"), "ac dc");
        assert_eq!(primary_artist_raw("Guns N\u{2019} Roses"), "guns n' roses");
        assert_eq!(primary_artist_raw("A\u{a0}&\u{a0}B"), "a");
    }

    #[test]
    fn folds_lookalikes_but_keeps_accents() {
        assert_eq!(fold_lookalikes("alt\u{2010}J"), "alt-J");
        assert_eq!(fold_lookalikes("33\u{2013}45\u{2014}78"), "33-45-78");
        assert_eq!(fold_lookalikes("\u{201C}Heroes\u{201D}"), "\"Heroes\"");
        assert_eq!(fold_lookalikes("Don\u{2019}t\u{a0}Stop"), "Don't Stop");
        assert_eq!(fold_lookalikes("a\u{200B}b\u{2026}"), "ab...");
        assert_eq!(fold_lookalikes("Beyoncé"), "Beyoncé");
    }

    #[test]
    fn lookalike_spellings_match() {
        let w = want("Guns N' Roses", "Sweet Child o' Mine", Some(356));
        let s = song(
            "1",
            "Guns N\u{2019} Roses",
            "Sweet Child o\u{2019} Mine",
            Some(356),
        );
        assert_eq!(score(&w, &s), 100);
        let w = want("alt-J", "Taro", None);
        let s = song("2", "alt\u{2010}J", "Taro", None);
        assert!(best_match(&w, &[s]).is_some());
    }

    #[test]
    fn different_credit_with_same_length_is_a_maybe() {
        let w = want("The Weeknd", "Blinding Lights", Some(200));
        let s = song("1", "Weeknd", "Blinding Lights", Some(201));
        assert_eq!(score(&w, &s), 0, "the artist mismatch fails the sure match");
        assert!(is_maybe(&w, &s));
        let other = song("2", "Someone Else", "Blinding Lights", Some(320));
        assert!(!is_maybe(&w, &other), "same title, nothing else in common");
    }

    #[test]
    fn same_album_is_a_maybe_hint() {
        let mut w = want("Various", "Intro", None);
        w.album = Some("Big Album".into());
        let mut s = song("1", "Some DJ", "Intro", None);
        s.album = Some("Big Album".into());
        assert!(is_maybe(&w, &s));
    }

    #[test]
    fn sure_matches_and_other_titles_are_not_maybes() {
        let w = want("Artist", "Song", Some(200));
        assert!(
            !is_maybe(&w, &song("1", "Artist", "Song", Some(200))),
            "that's a sure match"
        );
        assert!(!is_maybe(
            &w,
            &song("2", "Artist", "Different Thing", Some(200))
        ));
    }

    #[test]
    fn simon_and_garfunkel_credit_matches() {
        let w = want("Simon & Garfunkel", "The Boxer", None);
        let s = song("1", "Simon & Garfunkel", "The Boxer", None);
        assert!(best_match(&w, &[s]).is_some());
    }
}
