//! Subtitle Conversion Module (TTML / EBU-TT to SRT)
//!
//! Educational notes:
//! - Broadcast television often distributes subtitles in EBU-TT / TTML (Timed Text Markup Language)
//!   formats wrapped in XML, where time codes frequently adhere to SMPTE timebases (such as 10:00:00:00
//!   or 36,000 seconds corresponding to standardized studio master tapes).
//! - Desktop players like VLC require standard SubRip (.srt) subtitles starting from 00:00:00,000.
//! - This module parses TTML XML, strips style tags while preserving formatting linebreaks (<br/>),
//!   normalizes timecodes to video zero, and formats standard SRT cue blocks.

use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;
use std::sync::LazyLock;

static LANG_RE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r#"\bxml:lang\s*=\s*["']([^"']+)["']"#).unwrap()
});

/// Parses TTML time string into floating-point seconds.
/// Supports formats:
/// - `HH:MM:SS:FF` (frames at 25 fps European broadcast standard)
/// - `HH:MM:SS.mmm` or `HH:MM:SS,mmm`
/// - `MM:SS.mmm`
pub fn parse_time_to_seconds(t_str: &str) -> f64 {
    let sanitized = t_str.replace(',', ".");
    let parts: Vec<&str> = sanitized.split(':').collect();

    match parts.len() {
        4 => {
            // HH:MM:SS:FF (with FF as 25 frames per second)
            let h: f64 = parts[0].parse().unwrap_or(0.0);
            let m: f64 = parts[1].parse().unwrap_or(0.0);
            let s: f64 = parts[2].parse().unwrap_or(0.0);
            let f: f64 = parts[3].parse().unwrap_or(0.0);
            h * 3600.0 + m * 60.0 + s + f / 25.0
        }
        3 => {
            // HH:MM:SS.mmm
            let h: f64 = parts[0].parse().unwrap_or(0.0);
            let m: f64 = parts[1].parse().unwrap_or(0.0);
            let s: f64 = parts[2].parse().unwrap_or(0.0);
            h * 3600.0 + m * 60.0 + s
        }
        2 => {
            // MM:SS.mmm
            let m: f64 = parts[0].parse().unwrap_or(0.0);
            let s: f64 = parts[1].parse().unwrap_or(0.0);
            m * 60.0 + s
        }
        _ => 0.0,
    }
}

/// Converts floating-point seconds into SRT timestamp format: `00:00:00,000`.
pub fn seconds_to_srt_time(sec: f64) -> String {
    let non_neg = sec.max(0.0);
    let total_secs = non_neg.floor() as u64;
    let hours = total_secs / 3600;
    let minutes = (total_secs % 3600) / 60;
    let seconds = total_secs % 60;
    let millis = ((non_neg.fract() * 1000.0).round() as u64).min(999);

    format!("{:02}:{:02}:{:02},{:03}", hours, minutes, seconds, millis)
}

/// Extracts primary language code from the root xml:lang attribute (e.g. "de-DE" -> "de").
pub fn extract_ttml_lang_code(xml_data: &[u8]) -> String {
    let header_len = xml_data.len().min(4096);
    if let Ok(head_str) = std::str::from_utf8(&xml_data[..header_len]) {
        if let Some(caps) = LANG_RE.captures(head_str) {
            if let Some(matched) = caps.get(1) {
                let code = matched.as_str().split(&['-', '_'][..]).next().unwrap_or("sub").to_lowercase();
                if (2..=8).contains(&code.len()) && code.chars().all(|c| c.is_ascii_alphanumeric()) {
                    return code;
                }
            }
        }
    }
    "sub".to_string()
}

struct ParsedCue {
    begin: f64,
    end: f64,
    text: String,
}

/// Converts raw TTML/EBU-TT XML bytes into normalized, UTF-8 formatted SubRip (.srt) subtitles.
pub fn convert_ttml_to_srt(xml_data: &[u8]) -> Result<String, Box<dyn std::error::Error>> {
    let mut reader = Reader::from_reader(xml_data);
    reader.config_mut().trim_text(false);

    let mut buf = Vec::new();
    let mut cues: Vec<ParsedCue> = Vec::new();

    let mut in_p = false;
    let mut has_begin = false;
    let mut has_end = false;
    let mut current_begin = 0.0;
    let mut current_end = 0.0;
    let mut current_text = String::new();
    let mut min_begin_sec = f64::INFINITY;

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) if e.local_name().as_ref() == b"p" => {
                in_p = true;
                has_begin = false;
                has_end = false;
                current_begin = 0.0;
                current_end = 0.0;
                current_text.clear();

                for attr in e.attributes().flatten() {
                    match attr.key.local_name().as_ref() {
                        b"begin" => {
                            if let Ok(val) = std::str::from_utf8(&attr.value) {
                                current_begin = parse_time_to_seconds(val);
                                has_begin = true;
                                if current_begin < min_begin_sec {
                                    min_begin_sec = current_begin;
                                }
                            }
                        }
                        b"end" => {
                            if let Ok(val) = std::str::from_utf8(&attr.value) {
                                current_end = parse_time_to_seconds(val);
                                has_end = true;
                            }
                        }
                        _ => {}
                    }
                }
            }
            Ok(Event::Empty(e)) if e.local_name().as_ref() == b"br" => {
                if in_p {
                    current_text.push('\n');
                }
            }
            Ok(Event::Start(e)) if in_p && e.local_name().as_ref() == b"br" => {
                current_text.push('\n');
            }
            Ok(Event::Text(e)) if in_p => {
                if let Ok(t) = e.unescape() {
                    current_text.push_str(&t);
                }
            }
            Ok(Event::End(e)) if e.local_name().as_ref() == b"p" => {
                in_p = false;
                if !has_begin || !has_end {
                    continue;
                }
                // `unescape()` already resolved XML entities; the replaces below
                // only guard against double-escaped input seen in the wild.
                let cleaned = current_text
                    .replace("&amp;", "&")
                    .replace("&lt;", "<")
                    .replace("&gt;", ">")
                    .replace("&quot;", "\"")
                    .replace("&apos;", "'");

                let lines: Vec<&str> = cleaned
                    .lines()
                    .map(|l| l.trim())
                    .filter(|l| !l.is_empty())
                    .collect();
                let final_cue_text = lines.join("\n");

                if !final_cue_text.is_empty() {
                    cues.push(ParsedCue {
                        begin: current_begin,
                        end: current_end,
                        text: final_cue_text,
                    });
                }
            }
            Ok(Event::Eof) => break,
            Err(err) => return Err(format!("XML parse error: {}", err).into()),
            _ => {}
        }
        buf.clear();
    }

    // Determine timeline shift: if the first subtitle occurs around 10:00:00 (>= 36000s),
    // normalize the timeline to zero by subtracting 36000 seconds.
    let time_offset = if min_begin_sec.is_finite() && min_begin_sec >= 36000.0 {
        36000.0
    } else {
        0.0
    };

    let mut srt_output = String::new();
    for (i, cue) in cues.iter().enumerate() {
        let shifted_b = (cue.begin - time_offset).max(0.0);
        let mut shifted_e = (cue.end - time_offset).max(0.0);
        if shifted_e <= shifted_b {
            shifted_e = shifted_b + 2.0;
        }

        let begin_str = seconds_to_srt_time(shifted_b);
        let end_str = seconds_to_srt_time(shifted_e);

        srt_output.push_str(&format!("{}\n", i + 1));
        srt_output.push_str(&format!("{} --> {}\n", begin_str, end_str));
        srt_output.push_str(&format!("{}\n\n", cue.text));
    }

    Ok(srt_output)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn converts_span_text_and_breaks() {
        let xml = br##"<?xml version="1.0"?>
<tt xmlns="http://www.w3.org/ns/ttml" xml:lang="de-DE">
 <body><div>
  <p begin="00:00:01.000" end="00:00:03.500">Hallo <span tts:color="#fff">Welt</span><br/>Zeile 2</p>
  <p begin="00:00:04.000" end="00:00:05.000">Ende</p>
 </div></body>
</tt>"##;
        let srt = convert_ttml_to_srt(xml).unwrap();
        assert!(srt.contains("1\n00:00:01,000 --> 00:00:03,500\nHallo Welt\nZeile 2"), "{}", srt);
        assert!(srt.contains("2\n00:00:04,000 --> 00:00:05,000\nEnde"), "{}", srt);
    }

    #[test]
    fn shifts_ebu_tt_ten_hour_timeline() {
        let xml = br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
  <p begin="10:00:01.000" end="10:00:02.000">A</p>
  <p begin="10:00:05.000" end="10:00:06.000">B</p>
 </div></body></tt>"#;
        let srt = convert_ttml_to_srt(xml).unwrap();
        assert!(srt.contains("00:00:01,000 --> 00:00:02,000"), "{}", srt);
        assert!(srt.contains("00:00:05,000 --> 00:00:06,000"), "{}", srt);
    }

    #[test]
    fn skips_cues_without_timing() {
        let xml = br#"<tt xmlns="http://www.w3.org/ns/ttml"><body><div>
  <p>no timing</p>
  <p begin="00:00:01.000" end="00:00:02.000">ok</p>
 </div></body></tt>"#;
        let srt = convert_ttml_to_srt(xml).unwrap();
        assert!(!srt.contains("no timing"), "{}", srt);
        assert!(srt.contains("ok"), "{}", srt);
    }

    #[test]
    fn language_code_is_primary_subtag() {
        let xml = br#"<tt xml:lang="de-DE"></tt>"#;
        assert_eq!(extract_ttml_lang_code(xml), "de");
        assert_eq!(extract_ttml_lang_code(b"<tt></tt>"), "sub");
    }
}
