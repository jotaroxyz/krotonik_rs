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
    let title = words(&track.name);
    let duration = track.duration as f64 / 1000.0;
    let tolerance = (duration * 0.02).clamp(1.0, 5.0);
    let credited_title = format!("{artist} {title}");
    let reverse_title = format!("{title} {artist}");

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
                if name.split(' ').any(|word| {
                    matches!(
                        word,
                        "cover" | "covers" | "karaoke" | "tribute" | "nightcore"
                    )
                }) {
                    return None;
                }
                from_artist |= name == artist
                    || name.strip_suffix(" topic") == Some(artist.as_str())
                    || name
                        .strip_suffix("vevo")
                        .is_some_and(|base| base.replace(' ', "") == artist.replace(' ', ""));
            }
            let name = words(&video.title);
            let matches = |name: &str| {
                name == credited_title || name == reverse_title || (from_artist && name == title)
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
