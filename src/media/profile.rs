//! Media profiles: what each profile does with images, audio and video.

use serde::{Deserialize, Serialize};

use crate::media::audio::{AudioCodec, AudioSettings};
use crate::media::image::{ImageTarget, RestoreFormat};
use crate::media::video::{Speed, VideoCodec, VideoSettings};

/// Compression profile for mixed media.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum MediaProfile {
    /// Pixel/sample exact: lossless images become WebP lossless (or JPIX inside archives),
    /// PCM WAV becomes FLAC, already-lossy files and video are kept untouched.
    #[default]
    Lossless,
    /// Visually transparent: lossless images as in `lossless`, JPEG -> AVIF q75,
    /// video -> H.265 CRF 23 (medium), PCM audio -> FLAC, lossy audio kept.
    Balanced,
    /// Maximum savings: images -> AVIF q55 (WebP q80 with alpha), video -> AV1 CRF 38
    /// with Opus 96k, all audio -> Opus 96k.
    Small,
}

impl MediaProfile {
    pub fn name(self) -> &'static str {
        match self {
            MediaProfile::Lossless => "lossless",
            MediaProfile::Balanced => "balanced",
            MediaProfile::Small => "small",
        }
    }
}

/// Planned action for one image.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "action")]
pub enum ImageAction {
    Keep,
    Encode { target: ImageTarget, quality: u8 },
}

/// Planned action for one audio file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "action")]
pub enum AudioAction {
    Keep,
    Encode(AudioSettings),
}

/// Planned action for one video file.
#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "kebab-case", tag = "action")]
pub enum VideoAction {
    Keep,
    Encode(VideoSettings),
}

const LOSSY_IMAGE_EXTENSIONS: &[&str] = &["jpg", "jpeg"];
const PCM_AUDIO_EXTENSIONS: &[&str] = &["wav", "wave", "aif", "aiff"];

impl MediaProfile {
    /// Image policy; `has_alpha` steers the small profile to WebP (AVIF via ffmpeg drops alpha).
    pub fn image_action(self, extension: &str, has_alpha: bool) -> ImageAction {
        let pixel_lossless = RestoreFormat::from_extension(extension).is_some();
        let jpeg = LOSSY_IMAGE_EXTENSIONS.contains(&extension);
        match self {
            MediaProfile::Lossless => {
                if pixel_lossless {
                    ImageAction::Encode {
                        target: ImageTarget::WebpLossless,
                        quality: 100,
                    }
                } else {
                    ImageAction::Keep
                }
            }
            MediaProfile::Balanced => {
                if pixel_lossless {
                    ImageAction::Encode {
                        target: ImageTarget::WebpLossless,
                        quality: 100,
                    }
                } else if jpeg {
                    ImageAction::Encode {
                        target: ImageTarget::Avif,
                        quality: 75,
                    }
                } else {
                    ImageAction::Keep
                }
            }
            MediaProfile::Small => {
                if pixel_lossless || jpeg || extension == "webp" {
                    if has_alpha {
                        ImageAction::Encode {
                            target: ImageTarget::Webp,
                            quality: 80,
                        }
                    } else {
                        ImageAction::Encode {
                            target: ImageTarget::Avif,
                            quality: 55,
                        }
                    }
                } else {
                    ImageAction::Keep
                }
            }
        }
    }

    pub fn audio_action(self, extension: &str) -> AudioAction {
        let pcm = PCM_AUDIO_EXTENSIONS.contains(&extension);
        match self {
            MediaProfile::Lossless | MediaProfile::Balanced => {
                if pcm {
                    AudioAction::Encode(AudioSettings {
                        codec: AudioCodec::Flac,
                        kbps: 0,
                    })
                } else {
                    AudioAction::Keep
                }
            }
            MediaProfile::Small => {
                if extension == "opus" {
                    AudioAction::Keep
                } else {
                    AudioAction::Encode(AudioSettings {
                        codec: AudioCodec::Opus,
                        kbps: 96,
                    })
                }
            }
        }
    }

    pub fn video_action(self) -> VideoAction {
        match self {
            MediaProfile::Lossless => VideoAction::Keep,
            MediaProfile::Balanced => {
                VideoAction::Encode(VideoSettings::new(VideoCodec::H265, 23, Speed::Medium))
            }
            MediaProfile::Small => {
                let mut settings = VideoSettings::new(VideoCodec::Av1, 38, Speed::Medium);
                settings.copy_audio = false;
                settings.audio_kbps = 96;
                VideoAction::Encode(settings)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lossless_never_touches_lossy_media() {
        let profile = MediaProfile::Lossless;
        assert_eq!(profile.image_action("jpg", false), ImageAction::Keep);
        assert_eq!(profile.audio_action("mp3"), AudioAction::Keep);
        assert_eq!(profile.video_action(), VideoAction::Keep);
        assert!(matches!(
            profile.image_action("png", true),
            ImageAction::Encode {
                target: ImageTarget::WebpLossless,
                ..
            }
        ));
    }

    #[test]
    fn small_uses_webp_for_alpha() {
        assert!(matches!(
            MediaProfile::Small.image_action("png", true),
            ImageAction::Encode {
                target: ImageTarget::Webp,
                ..
            }
        ));
        assert!(matches!(
            MediaProfile::Small.image_action("jpg", false),
            ImageAction::Encode {
                target: ImageTarget::Avif,
                ..
            }
        ));
    }
}
