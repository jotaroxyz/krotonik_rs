//! Resolves public Spotify track metadata to a playable YouTube match.

use anyhow::{Context as _, Result, ensure};
use serde::Deserialize;
use serde_json::Value;
use unicode_normalization::{UnicodeNormalization, char::is_combining_mark};

use super::dashboard::safe_title;
use super::ytdlp::{self, METADATA_TIMEOUT, TrackInfo};

const MAX_EMBED_BYTES: usize = 256 * 1024;

#[derive(Deserialize)]
struct Track {
    name: String,
    artists: Vec<Artist>,
    duration: u64,
    #[serde(rename = "type")]
    kind: String,
    uri: String,
}

#[derive(Deserialize)]
struct Artist {
    name: String,
}

#[derive(Deserialize)]
struct Candidate {
    id: String,
    title: String,
    channel: Option<String>,
    uploader: Option<String>,
    duration: f64,
    url: String,
    ie_key: String,
}

pub(super) async fn resolve(id: &str) -> Result<TrackInfo> {
    let mut response = reqwest::Client::builder()
        .timeout(METADATA_TIMEOUT)
        .redirect(reqwest::redirect::Policy::none())
        .build()?
        .get(format!("https://open.spotify.com/embed/track/{id}"))
        .send()
        .await
        .context("Spotify track lookup failed")?;
    ensure!(
        response.status().is_success(),
        "Spotify track lookup returned {}",
        response.status()
    );
    let mut html = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .context("could not read Spotify track metadata")?
    {
        ensure!(
            html.len() + chunk.len() <= MAX_EMBED_BYTES,
            "Spotify track metadata is too large"
        );
        html.extend_from_slice(&chunk);
    }
    let track = parse_embed(std::str::from_utf8(&html)?, id)?;
    let artists = track
        .artists
        .iter()
        .map(|artist| artist.name.as_str())
        .collect::<Vec<_>>()
        .join(", ");
    let results = ytdlp::metadata(
        "youtube:search",
        &["--flat-playlist"],
        &format!("ytsearch6:{artists} {}", track.name),
    )
    .await
    .context("YouTube search for the Spotify track failed")?;
    let (url, duration) = matching_recording(&track, &artists, &results)
        .context("no matching public YouTube video found for this Spotify track")?;
    let mut verified = ytdlp::verify_youtube_audio(url).await?;
    verified.title = safe_title(&format!("{artists} — {}", track.name));
    verified.duration = Some(duration.ceil() as u64);
    Ok(verified)
}

fn parse_embed(html: &str, id: &str) -> Result<Track> {
    let json = html
        .split("<script")
        .skip(1)
        .find_map(|script| {
            let (attributes, content) = script.split_once('>')?;
            if attributes
                .split_ascii_whitespace()
                .any(|attr| matches!(attr, "id=\"__NEXT_DATA__\"" | "id='__NEXT_DATA__'"))
            {
                return content.split_once("</script>").map(|(json, _)| json);
            }
            None
        })
        .context("Spotify embed is missing track metadata")?;
    let mut data: Value =
        serde_json::from_str(json).context("Spotify returned invalid embed data")?;
    let entity = data
        .pointer_mut("/props/pageProps/state/data/entity")
        .context("Spotify track is unavailable")?;
    let track: Track =
        serde_json::from_value(entity.take()).context("Spotify returned invalid track metadata")?;
    ensure!(
        track.kind == "track"
            && track.uri == format!("spotify:track:{id}")
            && track.duration > 0
            && !words(&track.name).is_empty()
            && !track.artists.is_empty()
            && track
                .artists
                .iter()
                .all(|artist| !words(&artist.name).is_empty()),
        "Spotify did not return metadata for the requested track"
    );
    Ok(track)
}

fn matching_recording(track: &Track, artists: &str, results: &Value) -> Option<(String, f64)> {
    let artist = words(artists);
    let artist_names: Vec<_> = track
        .artists
        .iter()
        .map(|artist| words(&artist.name))
        .collect();
    let title = words(&track.name);
    let duration = track.duration as f64 / 1000.0;
    let tolerance = (duration * 0.02).clamp(1.0, 5.0);

    results
        .get("entries")?
        .as_array()?
        .iter()
        .take(6)
        .filter_map(|entry| {
            if entry["_type"] != "url" || entry.get("entries").is_some() {
                return None;
            }
            let video = Candidate::deserialize(entry).ok()?;
            let canonical = ytdlp::video_url(&video.id)?;
            let delta = (video.duration - duration).abs();
            if video.ie_key != "Youtube"
                || video.url != canonical
                || video.duration <= 0.0
                || delta > tolerance
            {
                return None;
            }
            let mut from_artist = false;
            for name in [video.channel, video.uploader].into_iter().flatten() {
                let name = words(&name);
                let known_artist = std::iter::once(&artist).chain(&artist_names).any(|artist| {
                    name == *artist
                        || name.strip_suffix(" topic") == Some(artist.as_str())
                        || name
                            .strip_suffix("vevo")
                            .is_some_and(|base| base.replace(' ', "") == artist.replace(' ', ""))
                });
                if !known_artist
                    && name.split(' ').any(|word| {
                        matches!(
                            word,
                            "cover" | "covers" | "karaoke" | "tribute" | "nightcore"
                        )
                    })
                {
                    return None;
                }
                from_artist |= known_artist;
            }
            let name = words(&video.title);
            let matches = |name: &str| {
                (from_artist && artist_names.len() == 1 && name == title)
                    || matches_credited_title(name, &title, &artist_names)
            };
            // only strip presentation labels, not words that may identify a different song or recording
            let presentation = if matches(&name) {
                0
            } else {
                [
                    (" official audio", 0),
                    (" audio", 0),
                    (" official visualizer", 1),
                    (" official visualiser", 1),
                    (" visualizer", 1),
                    (" visualiser", 1),
                    (" official music video", 2),
                    (" official video", 2),
                    (" music video", 2),
                    (" official lyric video", 3),
                    (" lyric video", 3),
                    (" lyrics", 3),
                ]
                .into_iter()
                .find_map(|(suffix, rank)| {
                    name.strip_suffix(suffix)
                        .filter(|base| matches(base))
                        .map(|_| rank)
                })?
            };
            Some((!from_artist, presentation, delta, canonical, video.duration))
        })
        .min_by(|a, b| {
            (a.0, a.1)
                .cmp(&(b.0, b.1))
                .then_with(|| a.2.total_cmp(&b.2))
        })
        .map(|(_, _, _, url, duration)| (url, duration))
}

fn matches_credited_title(name: &str, title: &str, artists: &[String]) -> bool {
    std::iter::once(0)
        .chain(name.match_indices(' ').map(|(index, _)| index + 1))
        .any(|start| {
            let Some(after) = strip_words(&name[start..], title) else {
                return false;
            };
            matches_credits(
                name[..start].trim_end(),
                after,
                artists,
                &mut vec![false; artists.len()],
                false,
            )
        })
}

fn matches_credits(
    before: &str,
    after: &str,
    artists: &[String],
    used: &mut [bool],
    following_artist: bool,
) -> bool {
    if before.is_empty() {
        return if after.is_empty() {
            used.iter().all(|used| *used)
        } else {
            matches_credits(after, "", artists, used, false)
        };
    }
    let marked = [
        "ft",
        "feat",
        "featuring",
        "with",
        "prod",
        "prod by",
        "produced by",
    ]
    .into_iter()
    .filter_map(|marker| strip_words(before, marker));
    let connector = following_artist
        .then(|| {
            ["and", "x"]
                .into_iter()
                .find_map(|word| strip_words(before, word))
        })
        .flatten();
    // try whole artist names before interpreting words in those names as credit markers
    for credit in std::iter::once(before).chain(marked).chain(connector) {
        for (index, artist) in artists.iter().enumerate() {
            if used[index] {
                continue;
            }
            let Some(rest) = strip_words(credit, artist) else {
                continue;
            };
            used[index] = true;
            let matched = matches_credits(rest, after, artists, used, true);
            used[index] = false;
            if matched {
                return true;
            }
        }
    }
    false
}

fn strip_words<'a>(value: &'a str, prefix: &str) -> Option<&'a str> {
    if value == prefix {
        Some("")
    } else {
        value.strip_prefix(prefix)?.strip_prefix(' ')
    }
}

fn words(value: &str) -> String {
    value
        .nfkd()
        .filter(|ch| !is_combining_mark(*ch))
        .flat_map(char::to_lowercase)
        .map(|ch| if ch.is_alphanumeric() { ch } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    const ID: &str = "1JSTJqkT5qHq8MDJnJbRE1";
    const EMBED: &str = include_str!("fixtures/spotify_track.html");

    fn hot_girl_summer() -> (Track, Value) {
        let track = parse_embed(
            include_str!("fixtures/spotify_hot_girl_summer.html"),
            "5p7wzpasI6uYdGJP7CUYQf",
        )
        .unwrap();
        let results =
            serde_json::from_str(include_str!("fixtures/youtube_hot_girl_summer.json")).unwrap();
        (track, results)
    }

    #[test]
    fn matches_public_structured_credits() {
        let (track, results) = hot_girl_summer();
        assert_eq!(
            matching_recording(&track, "MODELKI, Kizo, Malik Montana, Vłodarski", &results),
            Some((ytdlp::video_url("axDovVAu3iI").unwrap(), 163.0))
        );
    }

    fn accepts_title(track: &Track, title: &str, channel: &str) -> bool {
        let (_, mut results) = hot_girl_summer();
        let video = &mut results["entries"][0];
        video["title"] = title.into();
        video["channel"] = channel.into();
        video["uploader"] = channel.into();
        let artists = track
            .artists
            .iter()
            .map(|artist| artist.name.as_str())
            .collect::<Vec<_>>()
            .join(", ");
        matching_recording(track, &artists, &results).is_some()
    }

    #[test]
    fn accepts_complete_structured_and_plain_credits() {
        let (track, _) = hot_girl_summer();
        for title in [
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "HOT GIRL SUMMER - MODELKI ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER featuring Malik Montana & Kizo (produced by Vłodarski)",
            "MODELKI - HOT GIRL SUMMER (prod. Vłodarski) feat. Malik Montana, Kizo",
            "MODELKI (prod. Vłodarski) - HOT GIRL SUMMER ft. Kizo, Malik Montana",
            "MODELKI feat. Malik Montana, Kizo - HOT GIRL SUMMER (prod. Vłodarski)",
            "MODELKI ft. Kizo, Malik Montana (prod. Vłodarski) - HOT GIRL SUMMER",
            "MODELKI - HOT GIRL SUMMER prod by Vłodarski with Kizo and Malik Montana",
            "MODELKI, Kizo, Malik Montana, Vłodarski - HOT GIRL SUMMER",
            "HOT GIRL SUMMER - MODELKI, Kizo, Malik Montana, Vłodarski",
            "MODELKI x Kizo x Malik Montana x Vłodarski - HOT GIRL SUMMER",
            "MODELKI - HOT GIRL SUMMER ft. Malik Montana, Kizo (prod. Vłodarski) (Official Audio)",
        ] {
            assert!(
                accepts_title(&track, title, "MODELKI and 2 more"),
                "rejected {title}"
            );
        }
    }

    #[test]
    fn rejects_incomplete_duplicate_and_unknown_credits() {
        let (track, _) = hot_girl_summer();
        for title in [
            "HOT GIRL SUMMER",
            "HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana",
            "MODELKI MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski, Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana, MODELKI (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana Jr (prod. Vłodarski)",
            "UNKNOWN MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI UNKNOWN - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT UNKNOWN GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER UNKNOWN ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. UNKNOWN Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo UNKNOWN Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. UNKNOWN Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski) UNKNOWN",
            "MODELKI - HOT GIRL SUMMER ft. feat. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. prod. Vłodarski)",
            "MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski) ft.",
            "MODELKI - ft. HOT GIRL SUMMER Kizo, Malik Montana (prod. Vłodarski)",
            "and MODELKI - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
            "MODELKI and - HOT GIRL SUMMER ft. Kizo, Malik Montana (prod. Vłodarski)",
        ] {
            assert!(!accepts_title(&track, title, "MODELKI"), "accepted {title}");
        }
    }

    #[test]
    fn rejects_alternate_recordings_even_with_matching_duration() {
        let (track, results) = hot_girl_summer();
        let title = results["entries"][0]["title"].as_str().unwrap();
        for version in [
            "Remix",
            "PUMPSOUND Remix",
            "Cover",
            "Karaoke",
            "Live",
            "Extended",
            "Sped Up",
            "Slowed + Reverb",
            "Nightcore",
            "Acoustic",
            "Instrumental",
            "Radio Edit",
            "Remastered",
            "Mashup",
            "2025 Version",
            "Tribute",
        ] {
            for title in [
                format!("{title} ({version})"),
                title.replace("HOT GIRL SUMMER", &format!("HOT GIRL SUMMER ({version})")),
            ] {
                assert!(
                    !accepts_title(&track, &title, "MODELKI"),
                    "accepted {title}"
                );
            }
        }
        for channel in ["MODELKI Covers", "Karaoke", "Nightcore", "Tribute Band"] {
            assert!(!accepts_title(&track, title, channel), "accepted {channel}");
        }
    }

    #[test]
    fn preserves_exact_titles_and_whole_overlapping_artist_names() {
        let (mut track, _) = hot_girl_summer();
        for (song, artists, title, channel, expected) in [
            (
                "Featuring",
                &["MODELKI"][..],
                "MODELKI - Featuring",
                "MODELKI",
                true,
            ),
            (
                "Produced By",
                &["MODELKI"][..],
                "Produced By - MODELKI",
                "MODELKI",
                true,
            ),
            (
                "Live With Me",
                &["Cover Band"][..],
                "Cover Band - Live With Me",
                "Cover Band",
                true,
            ),
            (
                "Live With Me",
                &["Cover Band"][..],
                "Live With Me",
                "Cover Band - Topic",
                true,
            ),
            (
                "Live With Me",
                &["Cover Band"][..],
                "Live With Me",
                "CoverBandVEVO",
                true,
            ),
            (
                "Live With Me",
                &["Cover Band"][..],
                "Cover Band - With Me",
                "Cover Band",
                false,
            ),
            (
                "Song (Named Remix)",
                &["MODELKI"][..],
                "MODELKI - Song (Named Remix)",
                "MODELKI",
                true,
            ),
            (
                "Song (Named Remix)",
                &["MODELKI"][..],
                "MODELKI - Song",
                "MODELKI",
                false,
            ),
            (
                "Song (Named Remix)",
                &["MODELKI"][..],
                "MODELKI - Song (Other Remix)",
                "MODELKI",
                false,
            ),
            (
                "Song",
                &["MODELKI"][..],
                "MODELKI - Song (Named Remix)",
                "MODELKI",
                false,
            ),
            (
                "Song",
                &["Malik", "Malik Montana"][..],
                "Malik Montana - Song ft. Malik",
                "Malik Montana",
                true,
            ),
            (
                "Song",
                &["Malik", "Malik Montana"][..],
                "Malik - Song ft. Malik Montana",
                "Malik",
                true,
            ),
            (
                "Song",
                &["Malik", "Malik Montana"][..],
                "Malik Montana Malik - Song",
                "Malik",
                true,
            ),
            (
                "Song",
                &["Malik", "Malik Montana"][..],
                "Malik Montana - Song",
                "Malik",
                false,
            ),
            (
                "Song",
                &["Malik", "Malik Montana"][..],
                "Malik Malik - Song",
                "Malik",
                false,
            ),
            (
                "Song",
                &["Malik Montana"][..],
                "Malik - Song",
                "Malik Montana",
                false,
            ),
            (
                "Song",
                &["Feat", "Prod By Night"][..],
                "Feat - Song prod. Prod By Night",
                "Feat",
                true,
            ),
            (
                "Song",
                &["MODELKI", "By Night"][..],
                "MODELKI - Song prod. By Night",
                "MODELKI",
                true,
            ),
            (
                "Song Featuring You",
                &["MODELKI"][..],
                "MODELKI - Song Featuring You",
                "MODELKI",
                true,
            ),
            (
                "Song Featuring You",
                &["MODELKI"][..],
                "MODELKI - Song You",
                "MODELKI",
                false,
            ),
            ("Song Song", &["Song"][..], "Song Song Song", "Song", true),
            (
                "Song With You",
                &["MODELKI"][..],
                "MODELKI - Song You",
                "MODELKI",
                false,
            ),
        ] {
            track.name = song.into();
            track.artists = artists
                .iter()
                .map(|name| Artist {
                    name: (*name).into(),
                })
                .collect();
            assert_eq!(
                accepts_title(&track, title, channel),
                expected,
                "{song:?}, {artists:?}, {title:?}"
            );
        }
    }

    #[test]
    fn retains_candidate_validation_and_six_result_limit() {
        let (track, results) = hot_girl_summer();
        let video = results["entries"][0].clone();
        let artists = "MODELKI, Kizo, Malik Montana, Vłodarski";
        for (field, value) in [
            ("url", serde_json::json!("https://example.test/axDovVAu3iI")),
            ("url", serde_json::json!("https://youtu.be/axDovVAu3iI")),
            ("id", serde_json::json!("invalid")),
            ("ie_key", serde_json::json!("Generic")),
            ("_type", serde_json::json!("playlist")),
            ("entries", serde_json::json!([])),
            ("duration", serde_json::json!(null)),
            ("duration", serde_json::json!(0)),
            ("duration", serde_json::json!(-1)),
            ("duration", serde_json::json!(157)),
            ("duration", serde_json::json!(164)),
        ] {
            let mut invalid = video.clone();
            invalid[field] = value;
            let results = serde_json::json!({"entries": [invalid]});
            assert!(
                matching_recording(&track, artists, &results).is_none(),
                "accepted {field}: {results}"
            );
        }
        let mut results = serde_json::json!({"entries": vec![serde_json::json!({}); 6]});
        results["entries"]
            .as_array_mut()
            .unwrap()
            .push(video.clone());
        assert!(matching_recording(&track, artists, &results).is_none());
        results["entries"][5] = video;
        assert!(matching_recording(&track, artists, &results).is_some());
    }

    #[test]
    fn retains_clamped_two_percent_duration_tolerance() {
        let (mut track, mut results) = hot_girl_summer();
        for (duration, inside, outside) in [
            (10_000, [9.0, 11.0], [8.99, 11.01]),
            (160_601, [158.0, 163.0], [157.0, 164.0]),
            (600_000, [595.0, 605.0], [594.99, 605.01]),
        ] {
            track.duration = duration;
            for (values, expected) in [(inside, true), (outside, false)] {
                for value in values {
                    results["entries"][0]["duration"] = value.into();
                    assert_eq!(
                        matching_recording(
                            &track,
                            "MODELKI, Kizo, Malik Montana, Vłodarski",
                            &results
                        )
                        .is_some(),
                        expected,
                        "{duration}: {value}"
                    );
                }
            }
        }
    }

    #[tokio::test]
    #[ignore = "requires public network and yt-dlp with a clean --ignore-config wrapper"]
    async fn resolves_public_hot_girl_summer() {
        let track = resolve("5p7wzpasI6uYdGJP7CUYQf").await.unwrap();
        assert_eq!(track.url, "https://www.youtube.com/watch?v=axDovVAu3iI");
        assert_eq!(
            track.title,
            "MODELKI, Kizo, Malik Montana, Vłodarski — HOT GIRL SUMMER"
        );
        assert_eq!(track.duration, Some(163));
    }

    #[test]
    fn parses_public_embed_track() {
        let track = parse_embed(EMBED, ID).unwrap();
        assert_eq!(track.artists[0].name, "The Police");
        assert_eq!(track.name, "Every Breath You Take");
        assert_eq!(track.duration, 253_920);
        assert!(parse_embed(EMBED, "different-id").is_err());
        assert!(
            parse_embed(
                &EMBED.replace("\"type\":\"track\"", "\"type\":\"album\""),
                ID
            )
            .is_err()
        );
        assert!(parse_embed("<html>not available</html>", ID).is_err());
    }

    #[test]
    fn matches_audio_and_visualiser_but_not_shorter_video_or_false_matches() {
        let track = parse_embed(EMBED, ID).unwrap();
        let mut results: Value =
            serde_json::from_str(include_str!("fixtures/youtube_search.json")).unwrap();
        let pick = |results: &Value| matching_recording(&track, "The Police", results);
        assert_eq!(
            pick(&results),
            Some((ytdlp::video_url("6cucosmPj-A").unwrap(), 253.0))
        );
        results["entries"].as_array_mut().unwrap().remove(2);
        assert_eq!(
            pick(&results),
            Some((ytdlp::video_url("iOT_zuDHvVk").unwrap(), 254.0))
        );
        results["entries"].as_array_mut().unwrap().remove(3);
        assert_eq!(pick(&results), None);
    }

    #[test]
    fn rejects_wrong_artists_alternate_recordings_and_untrusted_results() {
        let track = parse_embed(EMBED, ID).unwrap();
        let mut results: Value =
            serde_json::from_str(include_str!("fixtures/youtube_search.json")).unwrap();
        let audio = results["entries"][2].clone();
        for (fields, value) in [
            (&["title"][..], "The Police - Every Breath You Take Again"),
            (&["title"][..], "The Police - Every Breath You Take (Cover)"),
            (
                &["title"][..],
                "The Police - Every Breath You Take (Karaoke)",
            ),
            (&["channel", "uploader"][..], "Another Artist"),
            (&["url"][..], "https://example.test/6cucosmPj-A"),
            (&["id"][..], "invalid"),
            (&["ie_key"][..], "Generic"),
            (&["_type"][..], "playlist"),
        ] {
            let mut invalid = audio.clone();
            for field in fields {
                invalid[*field] = value.into();
            }
            results["entries"] = serde_json::json!([invalid]);
            assert!(
                matching_recording(&track, "The Police", &results).is_none(),
                "accepted {fields:?}: {value}"
            );
        }
    }
}
