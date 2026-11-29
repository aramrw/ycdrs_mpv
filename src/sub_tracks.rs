use std::collections::hash_map::DefaultHasher;
use std::fs;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::mpv_ipc::MpvState;

/// A single timed subtitle cue loaded from `.srt`, `.vtt`, `.ass`, or an embedded video track.
#[derive(Clone, Debug, PartialEq)]
pub struct SubtitleCue {
    pub start: f64,
    pub end: f64,
    pub text: String,
}

fn parse_timestamp_sec(raw: &str) -> Option<f64> {
    let trimmed = raw.trim().split_whitespace().next()?;
    let norm = trimmed.replace(',', ".");
    let mut parts = norm.rsplit(':');
    let sec: f64 = parts.next()?.parse().ok()?;
    let min: f64 = parts.next()?.parse().ok()?;
    let hour: f64 = match parts.next() {
        Some(h) => h.parse().ok()?,
        None => 0.0,
    };
    Some(hour * 3600.0 + min * 60.0 + sec)
}

fn strip_markup_tags(line: &str) -> String {
    let mut out = String::with_capacity(line.len());
    let mut in_angle = false;
    let mut in_brace = false;
    for ch in line.chars() {
        match ch {
            '<' if !in_brace => in_angle = true,
            '>' if in_angle => in_angle = false,
            '{' if !in_angle => in_brace = true,
            '}' if in_brace => in_brace = false,
            _ if !in_angle && !in_brace => out.push(ch),
            _ => {}
        }
    }
    out
}

/// Parses `.srt` or `.vtt` subtitle text into sorted [`SubtitleCue`] entries.
pub fn parse_srt_or_vtt(content: &str) -> Vec<SubtitleCue> {
    let clean = content.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut cues = Vec::new();

    for block in clean.split("\n\n") {
        let lines: Vec<&str> = block.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        if lines.is_empty() {
            continue;
        }
        let Some((ts_idx, ts_line)) = lines.iter().enumerate().find(|(_, l)| l.contains("-->"))
        else {
            continue;
        };
        let Some((lhs, rhs)) = ts_line.split_once("-->") else {
            continue;
        };
        let (Some(start), Some(end)) = (parse_timestamp_sec(lhs), parse_timestamp_sec(rhs)) else {
            continue;
        };
        let text = lines[ts_idx + 1..]
            .iter()
            .map(|l| strip_markup_tags(l).trim().to_string())
            .filter(|l| !l.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        if !text.is_empty() && end > start {
            cues.push(SubtitleCue { start, end, text });
        }
    }

    cues.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.end.total_cmp(&b.end)));
    cues
}

/// Parses `.ass` / `.ssa` subtitle text into sorted [`SubtitleCue`] entries.
pub fn parse_ass(content: &str) -> Vec<SubtitleCue> {
    let clean = content.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    let mut cues = Vec::new();
    let mut in_events = false;
    let mut start_col = 1usize;
    let mut end_col = 2usize;
    let mut text_col = 9usize;
    let mut total_cols = 10usize;

    for raw_line in clean.lines() {
        let line = raw_line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !in_events {
            continue;
        }

        if let Some(fmt) = line.strip_prefix("Format:") {
            let cols: Vec<&str> = fmt.split(',').map(str::trim).collect();
            total_cols = cols.len().max(1);
            for (idx, col) in cols.iter().enumerate() {
                if col.eq_ignore_ascii_case("Start") {
                    start_col = idx;
                } else if col.eq_ignore_ascii_case("End") {
                    end_col = idx;
                } else if col.eq_ignore_ascii_case("Text") {
                    text_col = idx;
                }
            }
            continue;
        }

        let Some(body) = line.strip_prefix("Dialogue:") else {
            continue;
        };
        let fields: Vec<&str> = body.splitn(total_cols, ',').collect();
        if fields.len() <= text_col || fields.len() <= start_col || fields.len() <= end_col {
            continue;
        }
        let Some(start) = parse_timestamp_sec(fields[start_col]) else {
            continue;
        };
        let Some(end) = parse_timestamp_sec(fields[end_col]) else {
            continue;
        };

        let raw_text = fields[text_col]
            .replace("\\N", " ")
            .replace("\\n", " ")
            .replace("\\h", " ");
        let cleaned = strip_markup_tags(&raw_text)
            .split_whitespace()
            .collect::<Vec<_>>()
            .join(" ");
        if !cleaned.is_empty() && end > start {
            cues.push(SubtitleCue {
                start,
                end,
                text: cleaned,
            });
        }
    }

    cues.sort_by(|a, b| a.start.total_cmp(&b.start).then_with(|| a.end.total_cmp(&b.end)));
    cues
}

fn read_text_lossy(path: &Path) -> Option<String> {
    let bytes = fs::read(path).ok()?;
    Some(match String::from_utf8(bytes) {
        Ok(s) => s,
        Err(err) => String::from_utf8_lossy(err.as_bytes()).into_owned(),
    })
}

fn parse_sub_file(path: &Path) -> Vec<SubtitleCue> {
    let Some(content) = read_text_lossy(path) else {
        return Vec::new();
    };
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(str::to_ascii_lowercase)
        .unwrap_or_default();
    if matches!(ext.as_str(), "ass" | "ssa") {
        parse_ass(&content)
    } else {
        parse_srt_or_vtt(&content)
    }
}

/// Loads all subtitle cues for the currently active `mpv` subtitle track
/// (from the external subtitle file, matching sidecar, or extracted embedded track).
pub fn load_subtitle_cues(mpv_state: &MpvState) -> Vec<SubtitleCue> {
    let media_path = mpv_state.media_path.as_deref().map(Path::new);

    if let Some(track) = &mpv_state.active_sub_track {
        if let Some(ext_name) = track.external_filename.as_deref() {
            let ext_path = Path::new(ext_name);
            let resolved = if ext_path.is_absolute() {
                ext_path.to_path_buf()
            } else if let Some(parent) = media_path.and_then(|p| p.parent()) {
                parent.join(ext_path)
            } else {
                ext_path.to_path_buf()
            };
            let cues = parse_sub_file(&resolved);
            if !cues.is_empty() {
                return cues;
            }
        }

        if let Some(media) = media_path.filter(|p| p.is_file()) {
            let map_spec = if let Some(ff_idx) = track.ff_index {
                Some(format!("0:{ff_idx}"))
            } else {
                track.track_id.map(|id| format!("0:s:{}", id.saturating_sub(1)))
            };
            if let Some(map_arg) = map_spec {
                let mut hasher = DefaultHasher::new();
                media.to_string_lossy().hash(&mut hasher);
                map_arg.hash(&mut hasher);
                if let Ok(meta) = fs::metadata(media) {
                    meta.len().hash(&mut hasher);
                }
                let hash = hasher.finish();
                let cache_dir = std::env::temp_dir().join("yomichan_mpv_subs");
                let _ = fs::create_dir_all(&cache_dir);
                let cached_srt = cache_dir.join(format!("track_{hash:016x}.srt"));
                if !cached_srt.is_file() {
                    let _ = Command::new("ffmpeg")
                        .args([
                            "-y",
                            "-i",
                            media.to_string_lossy().as_ref(),
                            "-map",
                            &map_arg,
                            "-f",
                            "srt",
                            cached_srt.to_string_lossy().as_ref(),
                        ])
                        .output();
                }
                let cues = parse_sub_file(&cached_srt);
                if !cues.is_empty() {
                    return cues;
                }
            }
        }
    }

    if let Some(media) = media_path {
        if let Some(parent) = media.parent() {
            if let Some(stem) = media.file_stem().and_then(|s| s.to_str()) {
                for ext in ["srt", "ass", "ssa", "vtt"] {
                    let candidate = parent.join(format!("{stem}.{ext}"));
                    if candidate.is_file() {
                        let cues = parse_sub_file(&candidate);
                        if !cues.is_empty() {
                            return cues;
                        }
                    }
                }
            }
        }
    }

    Vec::new()
}

fn is_cjk_char(ch: char) -> bool {
    ch as u32 >= 0x3000
}

/// Merges all cues overlapping `[start_sec, end_sec]` (after shifting cue timings by `sub_delay`),
/// returning `(joined_text, cue_count)`.
pub fn merge_cues_in_range(
    cues: &[SubtitleCue],
    start_sec: f64,
    end_sec: f64,
    sub_delay: f64,
) -> (String, usize) {
    let mut parts: Vec<&str> = Vec::new();
    for cue in cues {
        let cs = cue.start + sub_delay;
        let ce = cue.end + sub_delay;
        let overlap = ce.min(end_sec) - cs.max(start_sec);
        if overlap <= 0.0 {
            continue;
        }
        let cue_dur = (ce - cs).max(0.0);
        let mid = (cs + ce) * 0.5;
        let significant = overlap >= 0.20
            || (cue_dur > 0.0 && overlap / cue_dur >= 0.25)
            || (mid >= start_sec && mid <= end_sec);
        if !significant {
            continue;
        }
        let text = cue.text.trim();
        if text.is_empty() {
            continue;
        }
        if parts.last().is_some_and(|prev| *prev == text) {
            continue;
        }
        parts.push(text);
    }

    if parts.is_empty() {
        return (String::new(), 0);
    }

    let count = parts.len();
    let mut joined = String::from(parts[0]);
    for part in &parts[1..] {
        let prev_cjk = joined.chars().last().is_some_and(is_cjk_char);
        let next_cjk = part.chars().next().is_some_and(is_cjk_char);
        if !(prev_cjk && next_cjk) {
            joined.push(' ');
        }
        joined.push_str(part);
    }

    (joined, count)
}

#[cfg(test)]
mod tests {
    use super::{merge_cues_in_range, parse_ass, parse_srt_or_vtt};

    #[test]
    fn parses_srt_and_merges_across_extended_bounds() {
        let srt = "\u{feff}1\r\n00:14:21,000 --> 00:14:23,500\r\n<i>hello</i> my name is\r\n\r\n2\r\n00:14:23,700 --> 00:14:29,800\r\nahmed al raquim\nal salim\r\n";
        let cues = parse_srt_or_vtt(srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].text, "hello my name is");
        assert_eq!(cues[1].text, "ahmed al raquim al salim");

        // Initial padding shouldn't swallow the second cue
        let (single, count1) = merge_cues_in_range(&cues, 860.85, 863.65, 0.0);
        assert_eq!(count1, 1);
        assert_eq!(single, "hello my name is");

        // Extending End across 14:23 -> 14:30 appends the second cue seamlessly
        let (merged, count2) = merge_cues_in_range(&cues, 861.0, 870.0, 0.0);
        assert_eq!(count2, 2);
        assert_eq!(merged, "hello my name is ahmed al raquim al salim");

        // Sub-delay shift moves cues forward (861..863.5 -> 863..865.5, next at 865.7)
        let (shifted, count_shift) = merge_cues_in_range(&cues, 863.2, 865.2, 2.0);
        assert_eq!(count_shift, 1);
        assert_eq!(shifted, "hello my name is");
    }

    #[test]
    fn parses_ass_dedups_layers_and_joins_cjk() {
        let ass = "[Events]\nFormat: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text\nDialogue: 0,0:00:10.00,0:00:12.00,Default,,0,0,0,,{\\an8}日本語が\nDialogue: 1,0:00:10.00,0:00:12.00,Border,,0,0,0,,日本語が\nDialogue: 0,0:00:12.10,0:00:14.00,Default,,0,0,0,,上手\\Nですね\n";
        let cues = parse_ass(ass);
        assert_eq!(cues.len(), 3);
        let (merged, count) = merge_cues_in_range(&cues, 10.0, 14.0, 0.0);
        assert_eq!(count, 2);
        assert_eq!(merged, "日本語が上手 ですね");
    }
}
