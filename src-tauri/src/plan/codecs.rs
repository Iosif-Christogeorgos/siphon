//! Codecs and containers as Siphon understands them, and which fit together.

use serde::{Deserialize, Serialize};

use crate::ytdlp::metadata::{Format, FormatKind};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    H264,
    Hevc,
    Vp9,
    Av1,
    Vp8,
    Other,
}

impl VideoCodec {
    /// Reads yt-dlp's codec string ("avc1.640028", "vp09.00.40.08", "av01.0.08M.08", …).
    /// When the site doesn't say, the file extension is a decent guess.
    pub fn of(format: &Format) -> Self {
        let Some(raw) = format.vcodec.as_deref().map(str::to_ascii_lowercase) else {
            return match format.ext.as_str() {
                "mp4" | "m4v" | "mov" => VideoCodec::H264,
                "webm" => VideoCodec::Vp9,
                _ => VideoCodec::Other,
            };
        };
        match raw.as_str() {
            c if c.starts_with("avc") || c.starts_with("h264") => VideoCodec::H264,
            c if c.starts_with("hev") || c.starts_with("hvc") || c.starts_with("h265") || c.starts_with("hevc") => {
                VideoCodec::Hevc
            }
            c if c.starts_with("vp09") || c.starts_with("vp9") => VideoCodec::Vp9,
            c if c.starts_with("av01") || c.starts_with("av1") => VideoCodec::Av1,
            c if c.starts_with("vp08") || c.starts_with("vp8") => VideoCodec::Vp8,
            _ => VideoCodec::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            VideoCodec::H264 => "H.264",
            VideoCodec::Hevc => "HEVC",
            VideoCodec::Vp9 => "VP9",
            VideoCodec::Av1 => "AV1",
            VideoCodec::Vp8 => "VP8",
            VideoCodec::Other => "video",
        }
    }

    /// Rough compression efficiency, for ranking streams of equal resolution
    /// when nothing else matters (a newer codec looks better per bit).
    pub fn efficiency(self) -> u8 {
        match self {
            VideoCodec::Av1 => 4,
            VideoCodec::Vp9 | VideoCodec::Hevc => 3,
            VideoCodec::H264 => 2,
            VideoCodec::Vp8 => 1,
            VideoCodec::Other => 0,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Aac,
    Opus,
    Mp3,
    Vorbis,
    Flac,
    Ac3,
    /// Uncompressed: a WAV, or the sound of a file on this PC; and an encode target (WAV, or Customize).
    Pcm,
    /// Apple's spatial audio (APAC), a second sound track in an iPhone's
    /// videos since 2024. FFmpeg reads it but can't decode it: it can only be
    /// copied, into an MP4 or a MOV, or left out.
    Apac,
    Other,
}

impl AudioCodec {
    pub fn of(format: &Format) -> Self {
        let Some(raw) = format.acodec.as_deref().map(str::to_ascii_lowercase) else {
            // Guess from the extension only where it is safe: a video file's
            // usual companion, or an extension that names one codec. A bare
            // .m4a or .webm audio track could hold several, so it stays unknown.
            let with_video = format.kind != FormatKind::Audio;
            return match format.ext.as_str() {
                "mp4" | "m4v" | "mov" if with_video => AudioCodec::Aac,
                "webm" if with_video => AudioCodec::Opus,
                "opus" => AudioCodec::Opus,
                "mp3" => AudioCodec::Mp3,
                "ogg" => AudioCodec::Vorbis,
                "flac" => AudioCodec::Flac,
                _ => AudioCodec::Other,
            };
        };
        AudioCodec::named(&raw)
    }

    /// The codec a site or ffprobe names: "mp4a.40.2", "aac", "opus", "pcm_s16le".
    pub fn named(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            c if c.starts_with("mp4a") || c.starts_with("aac") => AudioCodec::Aac,
            c if c.starts_with("opus") => AudioCodec::Opus,
            c if c.starts_with("mp3") => AudioCodec::Mp3,
            c if c.starts_with("vorbis") => AudioCodec::Vorbis,
            c if c.starts_with("flac") => AudioCodec::Flac,
            c if c.starts_with("ac-3") || c.starts_with("ec-3") || c.starts_with("ac3") || c.starts_with("eac3") => {
                AudioCodec::Ac3
            }
            // ffprobe's names for uncompressed sound: a WAV, a camera's MOV.
            c if c.starts_with("pcm_") => AudioCodec::Pcm,
            // Not "apac", ffprobe's name for another codec altogether.
            "apple_apac" => AudioCodec::Apac,
            _ => AudioCodec::Other,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            AudioCodec::Aac => "AAC",
            AudioCodec::Opus => "Opus",
            AudioCodec::Mp3 => "MP3",
            AudioCodec::Vorbis => "Vorbis",
            AudioCodec::Flac => "FLAC",
            AudioCodec::Ac3 => "Dolby Digital",
            AudioCodec::Pcm => "uncompressed PCM",
            AudioCodec::Apac => "Apple spatial audio",
            AudioCodec::Other => "audio",
        }
    }

    /// Whether FFmpeg can decode it, so that it can be converted. One that
    /// can't is copied where it may go and otherwise left out.
    pub fn decodable(self) -> bool {
        self != AudioCodec::Apac
    }

    /// Lossless codecs can't add detail that a lossy source already threw away.
    pub fn is_lossless(self) -> bool {
        matches!(self, AudioCodec::Flac | AudioCodec::Pcm)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Container {
    Mp4,
    Mkv,
    Webm,
    Mov,
    // Audio-only files.
    M4a,
    Mp3,
    Opus,
    Ogg,
    Flac,
    Wav,
}

impl Container {
    pub fn ext(self) -> &'static str {
        match self {
            Container::Mp4 => "mp4",
            Container::Mkv => "mkv",
            Container::Webm => "webm",
            Container::Mov => "mov",
            Container::M4a => "m4a",
            Container::Mp3 => "mp3",
            Container::Opus => "opus",
            Container::Ogg => "ogg",
            Container::Flac => "flac",
            Container::Wav => "wav",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Container::Mp4 => "MP4",
            Container::Mkv => "MKV",
            Container::Webm => "WebM",
            Container::Mov => "MOV",
            Container::M4a => "M4A",
            Container::Mp3 => "MP3",
            Container::Opus => "Opus",
            Container::Ogg => "Ogg",
            Container::Flac => "FLAC",
            Container::Wav => "WAV",
        }
    }

    /// "an MP4", "a WebM": as the name is said.
    pub fn with_article(self) -> String {
        let vowel = matches!(
            self,
            Container::Mp4 | Container::Mkv | Container::M4a | Container::Mp3 | Container::Opus | Container::Ogg
        );
        format!("{} {}", if vowel { "an" } else { "a" }, self.label())
    }

    pub fn is_audio_only(self) -> bool {
        !matches!(self, Container::Mp4 | Container::Mkv | Container::Webm | Container::Mov)
    }

    pub fn holds_video(self, codec: VideoCodec) -> bool {
        use VideoCodec::*;
        match self {
            Container::Mkv => true,
            Container::Mp4 => matches!(codec, H264 | Hevc | Av1 | Vp9),
            Container::Webm => matches!(codec, Vp9 | Vp8 | Av1),
            Container::Mov => matches!(codec, H264 | Hevc),
            _ => false,
        }
    }

    pub fn holds_audio(self, codec: AudioCodec) -> bool {
        use AudioCodec::*;
        match self {
            // Matroska has no name for Apple's spatial audio.
            Container::Mkv => codec != Apac,
            Container::Mp4 => matches!(codec, Aac | Mp3 | Opus | Ac3 | Flac | Apac),
            Container::Webm => matches!(codec, Opus | Vorbis),
            Container::Mov => matches!(codec, Aac | Pcm | Ac3 | Apac),
            Container::M4a => codec == Aac,
            Container::Mp3 => codec == Mp3,
            Container::Opus => codec == Opus,
            Container::Ogg => codec == Vorbis,
            Container::Flac => codec == Flac,
            Container::Wav => codec == Pcm,
        }
    }

    /// What to convert to when the wanted codec doesn't fit this container.
    pub fn default_video(self) -> VideoCodec {
        match self {
            Container::Webm => VideoCodec::Vp9,
            _ => VideoCodec::H264,
        }
    }

    pub fn default_audio(self) -> AudioCodec {
        match self {
            Container::Webm | Container::Opus => AudioCodec::Opus,
            Container::Ogg => AudioCodec::Vorbis,
            Container::Mp3 => AudioCodec::Mp3,
            Container::Flac => AudioCodec::Flac,
            Container::Wav => AudioCodec::Pcm,
            _ => AudioCodec::Aac,
        }
    }

    /// The tidiest container that holds both streams without conversion.
    pub fn natural(video: Option<VideoCodec>, audio: Option<AudioCodec>) -> Container {
        match video {
            None => match audio {
                Some(AudioCodec::Aac) => Container::M4a,
                Some(AudioCodec::Opus) => Container::Opus,
                Some(AudioCodec::Mp3) => Container::Mp3,
                Some(AudioCodec::Vorbis) => Container::Ogg,
                Some(AudioCodec::Flac) => Container::Flac,
                _ => Container::Mkv,
            },
            Some(video) => [Container::Mp4, Container::Webm]
                .into_iter()
                // Opus-in-MP4 is legal but poorly supported; WebM is its home.
                .filter(|c| !(*c == Container::Mp4 && audio == Some(AudioCodec::Opus)))
                .find(|c| c.holds_video(video) && audio.is_none_or(|a| c.holds_audio(a)))
                .unwrap_or(Container::Mkv),
        }
    }
}
