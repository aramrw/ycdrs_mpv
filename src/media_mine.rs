use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{SystemTime, UNIX_EPOCH};

use yomichan_gpui::drafts::payload_from_entry;
use yomichan_gpui::{
    LookupOutcome, PendingNotesDb, SharedYomichan, lookup_at_byte_offset, lookup_text,
    slice_from_byte_offset,
};
use yomichan_ipc::{DraftNotePayload, IpcClient, IpcResponse};
use yomichan_rs::TermDictionaryEntry;
use yomichan_rs::anki::core::NoteBuildOptions;

use crate::config::{MediaImageFormat, MpvConfig};
use crate::mpv_ipc::MpvState;

/// Exact media extraction range and format parameters for a mined note.
#[derive(Clone, Debug)]
pub struct ClipExtractOptions {
    pub start_sec: f64,
    pub end_sec: f64,
    pub image_format: MediaImageFormat,
    pub anim_fps: u32,
    pub media_width: u32,
    pub anim_max_duration_ms: u32,
    pub record_audio: bool,
    pub record_image: bool,
}

impl ClipExtractOptions {
    /// Builds default capture bounds from `mpv_state`'s current subtitle timing and `config`.
    pub fn from_mpv_state(mpv_state: &MpvState, config: &MpvConfig) -> Option<Self> {
        let (start, end) = (mpv_state.sub_start?, mpv_state.sub_end?);
        if end <= start {
            return None;
        }
        let pad = f64::from(config.audio_padding_ms) / 1000.0;
        Some(Self {
            start_sec: (start - pad).max(0.0),
            end_sec: end + pad,
            image_format: config.image_format,
            anim_fps: config.anim_fps,
            media_width: config.media_width,
            anim_max_duration_ms: config.anim_max_duration_ms,
            record_audio: config.record_audio,
            record_image: config.record_image,
        })
    }
}

/// Computes the effective end timestamp for GIF / Animated WebP captures,
/// honoring `anim_max_duration_ms` (`0` = full clip).
pub fn effective_anim_end(start: f64, end: f64, anim_max_duration_ms: u32) -> f64 {
    let min_end = start + 0.05;
    let clamped_end = end.max(min_end);
    if anim_max_duration_ms == 0 {
        clamped_end
    } else {
        let max_dur = f64::from(anim_max_duration_ms) / 1000.0;
        (start + max_dur).min(clamped_end).max(min_end)
    }
}

/// Formats seconds to `MM:SS.cc` (or `H:MM:SS.cc`) with 10ms precision.
pub fn format_ts_10ms(sec: f64) -> String {
    let clamped = sec.max(0.0);
    let total_cs = (clamped * 100.0).round() as u64;
    let cs = total_cs % 100;
    let total_secs = total_cs / 100;
    let s = total_secs % 60;
    let m = (total_secs / 60) % 60;
    let h = total_secs / 3600;
    if h > 0 {
        format!("{h}:{m:02}:{s:02}.{cs:02}")
    } else {
        format!("{m:02}:{s:02}.{cs:02}")
    }
}

/// Where `yomichan-mpv` sends lookups, searches, and mined cards:
/// either to a running `yomichan-app` host over cross-platform TCP IPC,
/// or directly against the local `.ycd` + `pending_notes.db` in standalone mode.
#[derive(Clone)]
pub enum LookupBackend {
    HostIpc(IpcClient),
    Standalone {
        ycd: SharedYomichan,
        drafts: PendingNotesDb,
    },
}

impl LookupBackend {
    pub fn is_host_ipc(&self) -> bool {
        matches!(self, Self::HostIpc(_))
    }

    pub fn lookup_at(
        &self,
        sentence: &str,
        byte_offset: usize,
    ) -> anyhow::Result<Option<(usize, LookupOutcome)>> {
        match self {
            Self::HostIpc(client) => {
                let Some((char_start, _)) = slice_from_byte_offset(sentence, byte_offset) else {
                    return Ok(None);
                };
                match client.lookup(sentence, Some(char_start))? {
                    IpcResponse::LookupResult {
                        query,
                        matched_text,
                        matched_byte_len,
                        entries_json,
                    } => {
                        let entries = yomichan_ipc::decode_entries(&entries_json);
                        let parsed_doms = (!entries.is_empty())
                            .then(|| yomichan_gpui::service::parse_outcome_doms(&entries));
                        Ok(Some((
                            char_start,
                            LookupOutcome {
                                query,
                                matched_text,
                                matched_byte_len,
                                entries,
                                segments: Vec::new(),
                                parsed_doms,
                            },
                        )))
                    }
                    IpcResponse::Error { message } => anyhow::bail!(message),
                    other => anyhow::bail!("unexpected IPC lookup response: {other:?}"),
                }
            }
            Self::Standalone { ycd, .. } => lookup_at_byte_offset(ycd, sentence, byte_offset),
        }
    }

    pub fn lookup_query(&self, query: &str) -> anyhow::Result<LookupOutcome> {
        match self {
            Self::HostIpc(client) => match client.lookup(query, None)? {
                IpcResponse::LookupResult {
                    query,
                    matched_text,
                    matched_byte_len,
                    entries_json,
                } => {
                    let entries = yomichan_ipc::decode_entries(&entries_json);
                    let parsed_doms = (!entries.is_empty())
                        .then(|| yomichan_gpui::service::parse_outcome_doms(&entries));
                    Ok(LookupOutcome {
                        query,
                        matched_text,
                        matched_byte_len,
                        entries,
                        segments: Vec::new(),
                        parsed_doms,
                    })
                }
                IpcResponse::Error { message } => anyhow::bail!(message),
                other => anyhow::bail!("unexpected IPC lookup response: {other:?}"),
            },
            Self::Standalone { ycd, .. } => lookup_text(ycd, query),
        }
    }

    pub fn mine_entry(
        &self,
        entry: &TermDictionaryEntry,
        sentence: Option<&str>,
        mpv_state: &MpvState,
        config: &MpvConfig,
        clip: Option<&ClipExtractOptions>,
    ) -> anyhow::Result<String> {
        let effective_clip = clip
            .cloned()
            .or_else(|| ClipExtractOptions::from_mpv_state(mpv_state, config));
        let media = match effective_clip.as_ref() {
            Some(c) => extract_media(mpv_state, c),
            None => ExtractedMedia::default(),
        };

        self.submit_entry_with_media(entry, sentence, &media)
    }

    pub fn mine_clip_card(
        &self,
        term: &str,
        sentence: &str,
        mpv_state: &MpvState,
        config: &MpvConfig,
        clip: &ClipExtractOptions,
    ) -> anyhow::Result<String> {
        let trimmed_term = term.trim();
        if !trimmed_term.is_empty() {
            if let Ok(outcome) = self.lookup_query(trimmed_term) {
                if let Some(entry) = outcome.entries.into_iter().next() {
                    let media = extract_media(mpv_state, clip);
                    let sentence_opt = (!sentence.trim().is_empty()).then_some(sentence);
                    return self.submit_entry_with_media(&entry, sentence_opt, &media);
                }
            }
        }

        let media = extract_media(mpv_state, clip);
        let mut payload = DraftNotePayload {
            term: trimmed_term.to_string(),
            reading: String::new(),
            definition: String::new(),
            sentence: (!sentence.trim().is_empty()).then(|| sentence.to_string()),
            audio_path: media.audio.as_deref().and_then(|p| p.to_str()).map(ToOwned::to_owned),
            image_path: media.image.as_deref().and_then(|p| p.to_str()).map(ToOwned::to_owned),
            tags: vec!["mpv".to_string()],
            serialized_entry_json: None,
            profile: None,
        };

        match self {
            Self::HostIpc(client) => {
                client.queue_anki_draft(payload)?;
                Ok("Sent to Host".to_string())
            }
            Self::Standalone { ycd, drafts } => {
                payload.profile = Some(ycd.active_profile_name());
                drafts.insert_payload(&payload)?;
                Ok("Drafted".to_string())
            }
        }
    }

    fn submit_entry_with_media(
        &self,
        entry: &TermDictionaryEntry,
        sentence: Option<&str>,
        media: &ExtractedMedia,
    ) -> anyhow::Result<String> {
        match self {
            Self::HostIpc(client) => {
                let mut payload = payload_from_entry(
                    entry,
                    sentence,
                    media.audio.as_deref().and_then(|p| p.to_str()),
                    media.image.as_deref().and_then(|p| p.to_str()),
                );
                payload.tags.push("mpv".to_string());
                client.queue_anki_draft(payload)?;
                Ok("Sent to Host".to_string())
            }
            Self::Standalone { ycd, drafts } => {
                let push_outcome = {
                    let ycd_guard = ycd.0.read();
                    let anki = ycd_guard.anki();

                    let opts = NoteBuildOptions {
                        sentence: sentence.map(ToOwned::to_owned),
                        sentence_audio: media.audio.clone(),
                        image: media.image.clone(),
                        extra_tags: vec!["mpv".to_string()],
                        ..Default::default()
                    };

                    anki.build_note(entry, &opts)
                        .and_then(|note| anki.add_notes(&[note]))
                };

                if let Ok(ids) = push_outcome {
                    return Ok(match ids.first() {
                        Some(Some(_)) => "Added".to_string(),
                        Some(None) => "Duplicate".to_string(),
                        None => "Added".to_string(),
                    });
                }

                // Fallback: save into pending_notes.db so mined media is never lost.
                let mut payload = payload_from_entry(
                    entry,
                    sentence,
                    media.audio.as_deref().and_then(|p| p.to_str()),
                    media.image.as_deref().and_then(|p| p.to_str()),
                );
                payload.tags.push("mpv".to_string());
                payload.profile = Some(ycd.active_profile_name());
                drafts.insert_payload(&payload)?;
                Ok("Drafted".to_string())
            }
        }
    }
}

#[derive(Default)]
struct ExtractedMedia {
    audio: Option<PathBuf>,
    image: Option<PathBuf>,
}

fn extract_media(mpv_state: &MpvState, clip: &ClipExtractOptions) -> ExtractedMedia {
    let Some(media_path) = mpv_state.resolved_media_path() else {
        return ExtractedMedia::default();
    };
    if !media_path.is_file() {
        return ExtractedMedia::default();
    }
    let media_path_cow = media_path.to_string_lossy();
    let media_path_str = media_path_cow.as_ref();

    let start = clip.start_sec.max(0.0);
    let end = clip.end_sec.max(start + 0.05);

    let out_dir = std::env::temp_dir().join("yomichan_mpv_media");
    if fs::create_dir_all(&out_dir).is_err() {
        return ExtractedMedia::default();
    }

    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);

    let audio = if clip.record_audio {
        let audio_path = out_dir.join(format!("clip_{stamp}.mp3"));
        let ok = run_tool(
            "ffmpeg",
            &[
                "-y".to_string(),
                "-ss".to_string(),
                format!("{start:.3}"),
                "-to".to_string(),
                format!("{end:.3}"),
                "-i".to_string(),
                media_path_str.to_string(),
                "-vn".to_string(),
                "-acodec".to_string(),
                "libmp3lame".to_string(),
                "-ab".to_string(),
                "128k".to_string(),
                audio_path.to_string_lossy().into_owned(),
            ],
        );
        ok.then_some(audio_path)
    } else {
        None
    };

    let image = if clip.record_image {
        let width = clip.media_width.clamp(240, 1920);
        let fps = clip.anim_fps.clamp(4, 30);
        let anim_end = effective_anim_end(start, end, clip.anim_max_duration_ms);
        match clip.image_format {
            MediaImageFormat::StillJpeg => {
                extract_still_jpeg(media_path_str, &out_dir, stamp, start, end, width)
            }
            MediaImageFormat::Gif => {
                extract_gif(media_path_str, &out_dir, stamp, start, anim_end, width, fps)
            }
            MediaImageFormat::AnimatedWebp => extract_animated_webp(
                media_path_str,
                &out_dir,
                stamp,
                start,
                anim_end,
                width,
                fps,
            ),
        }
    } else {
        None
    };

    ExtractedMedia { audio, image }
}

fn extract_still_jpeg(
    media_path: &str,
    out_dir: &Path,
    stamp: u128,
    start: f64,
    end: f64,
    width: u32,
) -> Option<PathBuf> {
    let mid = (start + end) * 0.5;
    let image_path = out_dir.join(format!("frame_{stamp}.jpg"));
    let ok = run_tool(
        "ffmpeg",
        &[
            "-y".to_string(),
            "-ss".to_string(),
            format!("{mid:.3}"),
            "-i".to_string(),
            media_path.to_string(),
            "-vframes".to_string(),
            "1".to_string(),
            "-vf".to_string(),
            format!("scale={width}:-1"),
            image_path.to_string_lossy().into_owned(),
        ],
    );
    ok.then_some(image_path)
}

fn extract_gif(
    media_path: &str,
    out_dir: &Path,
    stamp: u128,
    start: f64,
    end: f64,
    width: u32,
    fps: u32,
) -> Option<PathBuf> {
    let gif_path = out_dir.join(format!("clip_{stamp}.gif"));
    let vf = format!(
        "fps={fps},scale={width}:-1:flags=lanczos,split[s0][s1];[s0]palettegen=stats_mode=diff[p];[s1][p]paletteuse=dither=bayer:bayer_scale=3"
    );
    let ok = run_tool(
        "ffmpeg",
        &[
            "-y".to_string(),
            "-ss".to_string(),
            format!("{start:.3}"),
            "-to".to_string(),
            format!("{end:.3}"),
            "-i".to_string(),
            media_path.to_string(),
            "-vf".to_string(),
            vf,
            "-loop".to_string(),
            "0".to_string(),
            gif_path.to_string_lossy().into_owned(),
        ],
    );
    ok.then_some(gif_path)
}

fn extract_animated_webp(
    media_path: &str,
    out_dir: &Path,
    stamp: u128,
    start: f64,
    end: f64,
    width: u32,
    fps: u32,
) -> Option<PathBuf> {
    let webp_path = out_dir.join(format!("clip_{stamp}.webp"));
    let vf = format!("fps={fps},scale={width}:-1:flags=lanczos");

    // 1. Try direct ffmpeg libwebp_anim encoder if available in user's ffmpeg build.
    let direct_ok = run_tool(
        "ffmpeg",
        &[
            "-y".to_string(),
            "-ss".to_string(),
            format!("{start:.3}"),
            "-to".to_string(),
            format!("{end:.3}"),
            "-i".to_string(),
            media_path.to_string(),
            "-vcodec".to_string(),
            "libwebp_anim".to_string(),
            "-vf".to_string(),
            vf.clone(),
            "-lossless".to_string(),
            "0".to_string(),
            "-compression_level".to_string(),
            "4".to_string(),
            "-q:v".to_string(),
            "75".to_string(),
            "-loop".to_string(),
            "0".to_string(),
            "-an".to_string(),
            "-vsync".to_string(),
            "0".to_string(),
            webp_path.to_string_lossy().into_owned(),
        ],
    );
    if direct_ok && webp_path.is_file() {
        return Some(webp_path);
    }

    // 2. Homebrew ffmpeg often lacks libwebp; extract PNG frames + assemble with img2webp.
    let frames_dir = out_dir.join(format!("frames_{stamp}"));
    if fs::create_dir_all(&frames_dir).is_ok() {
        let pattern = frames_dir.join("frame_%04d.png");
        let frames_ok = run_tool(
            "ffmpeg",
            &[
                "-y".to_string(),
                "-ss".to_string(),
                format!("{start:.3}"),
                "-to".to_string(),
                format!("{end:.3}"),
                "-i".to_string(),
                media_path.to_string(),
                "-vf".to_string(),
                vf,
                pattern.to_string_lossy().into_owned(),
            ],
        );

        let mut frame_paths: Vec<PathBuf> = if frames_ok {
            fs::read_dir(&frames_dir)
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path())
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("png"))
                .collect()
        } else {
            Vec::new()
        };
        frame_paths.sort();

        if !frame_paths.is_empty() {
            let frame_ms = (1000 / fps.max(1)).max(20);
            let mut args = vec![
                "-loop".to_string(),
                "0".to_string(),
                "-lossy".to_string(),
                "-q".to_string(),
                "75".to_string(),
                "-m".to_string(),
                "4".to_string(),
                "-d".to_string(),
                frame_ms.to_string(),
            ];
            for fp in &frame_paths {
                args.push(fp.to_string_lossy().into_owned());
            }
            args.push("-o".to_string());
            args.push(webp_path.to_string_lossy().into_owned());

            let img2webp_ok = run_tool("img2webp", &args);
            let _ = fs::remove_dir_all(&frames_dir);
            if img2webp_ok && webp_path.is_file() {
                return Some(webp_path);
            }
        } else {
            let _ = fs::remove_dir_all(&frames_dir);
        }
    }

    // 3. Fallback: generate GIF and convert with gif2webp if installed, otherwise keep GIF.
    let gif_path = extract_gif(media_path, out_dir, stamp, start, end, width, fps)?;
    let gif2webp_ok = run_tool(
        "gif2webp",
        &[
            "-q".to_string(),
            "75".to_string(),
            "-m".to_string(),
            "4".to_string(),
            gif_path.to_string_lossy().into_owned(),
            "-o".to_string(),
            webp_path.to_string_lossy().into_owned(),
        ],
    );
    if gif2webp_ok && webp_path.is_file() {
        let _ = fs::remove_file(&gif_path);
        Some(webp_path)
    } else {
        Some(gif_path)
    }
}

fn run_tool(program: &str, args: &[String]) -> bool {
    match Command::new(program).args(args).output() {
        Ok(out) => {
            if !out.status.success() {
                tracing::debug!(
                    "{program} failed ({}): {}",
                    out.status,
                    String::from_utf8_lossy(&out.stderr).trim()
                );
                false
            } else {
                true
            }
        }
        Err(err) => {
            tracing::debug!("failed to run {program}: {err}");
            false
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{effective_anim_end, format_ts_10ms};

    #[test]
    fn formats_timestamps_to_10ms() {
        assert_eq!(format_ts_10ms(-1.0), "00:00.00");
        assert_eq!(format_ts_10ms(12.345), "00:12.35");
        assert_eq!(format_ts_10ms(65.4), "01:05.40");
        assert_eq!(format_ts_10ms(3723.4), "1:02:03.40");
    }

    #[test]
    fn caps_animation_end_duration() {
        assert!((effective_anim_end(10.0, 16.0, 0) - 16.0).abs() < 1e-6);
        assert!((effective_anim_end(10.0, 11.2, 2500) - 11.2).abs() < 1e-6);
        assert!((effective_anim_end(10.0, 16.0, 2500) - 12.5).abs() < 1e-6);
    }
}
