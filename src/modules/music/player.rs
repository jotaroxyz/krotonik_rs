//! songbird input for the ffmpeg pipeline.

use std::process::ChildStdout;

use songbird::input::{Input, RawAdapter, core::io::MediaSource};

use super::ytdlp::RawAudio;

/// Wraps raw f32 PCM, 48 kHz, stereo into a live songbird input.
pub fn input(audio: ChildStdout) -> Input {
    raw_input(RawAudio(audio))
}

fn raw_input(audio: impl MediaSource + 'static) -> Input {
    RawAdapter::new(audio, 48_000, 2).into()
}

#[cfg(test)]
mod tests {
    use std::io::Cursor;

    use songbird::input::{
        Input, LiveInput,
        codecs::{get_codec_registry, get_probe},
        core::audio::{AudioBufferRef, Signal},
    };

    use super::raw_input;

    #[test]
    fn decodes_stereo_f32_pcm() {
        let bytes = [0.25_f32, -0.5, 0.75, -1.0]
            .into_iter()
            .flat_map(f32::to_le_bytes)
            .collect::<Vec<_>>();
        let Input::Live(live, _) = raw_input(Cursor::new(bytes)) else {
            panic!("expected a live PCM input");
        };
        let LiveInput::Parsed(mut parsed) = live
            .promote(get_codec_registry(), get_probe())
            .expect("Songbird should find a decoder for f32le PCM")
        else {
            panic!("expected a parsed PCM input");
        };
        let packet = parsed.format.next_packet().unwrap();
        let AudioBufferRef::F32(decoded) = parsed.decoder.decode(&packet).unwrap() else {
            panic!("expected f32 PCM samples");
        };
        assert_eq!(decoded.spec().rate, 48_000);
        assert_eq!(decoded.spec().channels.count(), 2);
        assert_eq!(decoded.chan(0), &[0.25, 0.75]);
        assert_eq!(decoded.chan(1), &[-0.5, -1.0]);
    }
}
