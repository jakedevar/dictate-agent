//! Turning protocol values into something a person reads in a terminal.
//!
//! Two rules the protocol makes explicit, honored here rather than papered
//! over:
//!
//! - **`awaiting_consent` is not a result.** It is a pending portal prompt, so
//!   it is rendered as pending and never as success or failure.
//! - **An absent transcript is not an empty one.** History shows `—` for text
//!   that is being withheld and `(silence)` for a session where nothing was
//!   said, because those are different facts.

use crate::safe::{block, inline};
use dictate_proto::{
    CommandResult, Event, HistoryAnalytics, HistoryPage, InjectionOutcome, StageTiming,
    StageTimings, Status, Transcript,
};

/// Print a command result.
pub fn result(result: &CommandResult, json: bool) {
    if json {
        println!("{}", serde_json::to_string(result).unwrap_or_default());
        return;
    }
    match result {
        CommandResult::Ack => println!("ok"),
        CommandResult::SessionStarted { session_id } => {
            println!("recording  (session {})", session_id.as_str());
        }
        CommandResult::SessionStopped { session_id } => {
            println!("stopping   (session {})", session_id.as_str());
        }
        CommandResult::SessionCancelled { session_id } => {
            println!("cancelled  (session {})", session_id.as_str());
        }
        CommandResult::Status(status) => print_status(status),
        CommandResult::Context(profile) => {
            // JSON includes all overrides, making discovery useful for writing
            // profiles without linking the context/X11 implementation.
            println!(
                "{}",
                serde_json::to_string_pretty(profile).expect("profile is serializable")
            );
        }
        CommandResult::History(page) => print_history(page),
        CommandResult::HistoryAnalytics(analytics) => print_history_analytics(analytics),
        CommandResult::Transcript(t) => print_transcript(t),
        CommandResult::Handshake(h) => {
            println!("{} {}", inline(&h.server.name), inline(&h.server.version));
        }
        CommandResult::Dictionary { entries } => {
            for e in entries {
                println!(
                    "{:<5} {:<24} {:<8} {}{}",
                    e.id.map(|id| id.to_string()).unwrap_or_default(),
                    inline(&e.phrase),
                    if e.enabled { "enabled" } else { "disabled" },
                    inline(&e.sounds_like.join(", ")),
                    if e.apps.is_empty() {
                        String::new()
                    } else {
                        format!(" [apps: {}]", inline(&e.apps.join(", ")))
                    }
                );
            }
        }
        CommandResult::DictionaryEntry { entry } => println!(
            "{} {}",
            entry.id.map(|id| id.to_string()).unwrap_or_default(),
            inline(&entry.phrase)
        ),
        CommandResult::DictionarySuggestions { suggestions } => {
            for s in suggestions {
                println!(
                    "{:<24} {} occurrences / {} days ({}) {} → {}",
                    inline(&s.entry.phrase),
                    s.count,
                    s.days,
                    inline(&s.reason),
                    inline(&s.entry.sounds_like.join(", ")),
                    inline(&s.entry.phrase)
                );
            }
        }
        CommandResult::Deleted { id } => println!("deleted {id}"),
        CommandResult::Snippets { snippets } => {
            for s in snippets {
                // One line each: a multi-line expansion shows its first line.
                let first = inline(s.expansion.lines().next().unwrap_or(""));
                let more = if s.expansion.lines().nth(1).is_some() {
                    " …"
                } else {
                    ""
                };
                println!(
                    "{:<5} {:<24} {:<8} {first}{more}{}",
                    s.id.map(|id| id.to_string()).unwrap_or_default(),
                    inline(&s.trigger),
                    if s.enabled { "enabled" } else { "disabled" },
                    if s.apps.is_empty() {
                        String::new()
                    } else {
                        format!(" [apps: {}]", inline(&s.apps.join(", ")))
                    }
                );
            }
        }
        CommandResult::Notes { notes } => print_notes(notes),
        CommandResult::Snippet { snippet } => println!(
            "{} {}",
            snippet.id.map(|id| id.to_string()).unwrap_or_default(),
            inline(&snippet.trigger)
        ),
        // A result this build does not model. Degrade rather than fail — the
        // daemon may simply be newer than the CLI.
        other => println!("{}", other.name()),
    }
}

/// `YYYY-MM-DD HH:MM` in UTC for a Unix-epoch millisecond timestamp. Done by
/// hand (proleptic Gregorian, days-from-civil) because this binary links no
/// date library and a startup-time-sensitive client should not gain one.
pub(crate) fn utc_minute(ms: i64) -> String {
    let secs = ms.div_euclid(1000);
    let days = secs.div_euclid(86_400);
    let rem = secs.rem_euclid(86_400);
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}",
        rem / 3600,
        rem % 3600 / 60
    )
}

fn print_notes(notes: &[dictate_proto::Note]) {
    if notes.is_empty() {
        println!("no notes");
        return;
    }
    for note in notes {
        // One row per note: a multi-line note shows its first line and a mark.
        let first = note.text.lines().next().unwrap_or("");
        let more = if note.text.lines().nth(1).is_some() {
            " …"
        } else {
            ""
        };
        println!(
            "{:>5}  {}  {}{more}",
            note.id,
            utc_minute(note.ts_ms),
            truncate(first, 72)
        );
    }
}

fn print_history_analytics(analytics: &HistoryAnalytics) {
    match analytics.overall_wpm {
        Some(wpm) => println!("wpm      {wpm:.1}"),
        None => println!("wpm      —"),
    }
    println!("today    {} words", analytics.words_today);
    println!(
        "streak   {} days (best {})",
        analytics.current_streak_days, analytics.longest_streak_days
    );
    for day in &analytics.words_by_day {
        println!("{:<10} {}", day.day, day.words);
    }
}

/// The formatter's observed health. A formatter that fails open is invisible
/// everywhere else, so anything but healthy is spelled out and points at
/// `dictate doctor`.
fn formatter_line(f: &dictate_proto::FormatterStatus) -> String {
    use dictate_proto::FormatterHealth as H;
    let model = inline(f.model.as_deref().unwrap_or("?"));
    match &f.health {
        H::Disabled => "format   disabled".to_string(),
        H::Ok => format!("format   {model} (ok)"),
        H::Unchecked => format!("format   {model} (not checked yet)"),
        other => format!(
            "format   {model} — {}: dictations are typed UNFORMATTED{} (run `dictate doctor`)",
            other.as_str().replace('_', " ").to_uppercase(),
            f.detail
                .as_deref()
                .map(|d| format!(" [{}]", inline(d)))
                .unwrap_or_default()
        ),
    }
}

/// Whether the microphone is open — the privacy-relevant fact.
fn audio_line(a: &dictate_proto::AudioStatus) -> String {
    if !a.capture_enabled {
        return "mic      disabled (audio-less mode: uploads only)".to_string();
    }
    match (a.input_open, a.pre_roll_ms.unwrap_or(0)) {
        (true, ms) if ms > 0 => {
            format!("mic      OPEN while idle for the {ms} ms pre-roll (audio.pre_roll_ms = 0 closes it)")
        }
        (true, _) => "mic      open (recording)".to_string(),
        (false, 0) => "mic      closed while idle (pre-roll off)".to_string(),
        (false, ms) => format!("mic      not open (wanted for the {ms} ms pre-roll)"),
    }
}

fn print_status(status: &Status) {
    println!("state    {}", status.state.as_str());
    if let Some(session) = &status.session {
        println!(
            "session  {} ({}, {})",
            session.session_id.as_str(),
            session.state.as_str(),
            session.mode.as_str()
        );
    }
    println!(
        "daemon   {} {} (protocol v{})",
        inline(&status.daemon.name),
        inline(&status.daemon.version),
        status.daemon.protocol_version
    );
    if let Some(pid) = status.daemon.pid {
        print!("pid      {pid}");
        if let Some(uptime) = status.daemon.uptime_ms {
            print!("  up {}", human_duration(uptime));
        }
        println!();
    }
    if let Some(model) = &status.model {
        println!(
            "model    {} ({}{})",
            inline(&model.name),
            if model.loaded { "loaded" } else { "not loaded" },
            model
                .backend
                .as_ref()
                .map(|b| format!(", {}", inline(b)))
                .unwrap_or_default()
        );
    }

    if let Some(formatter) = &status.formatter {
        println!("{}", formatter_line(formatter));
    }
    if let Some(audio) = &status.audio {
        println!("{}", audio_line(audio));
    }

    let f = &status.capabilities.features;
    let mut on: Vec<&str> = Vec::new();
    for (name, enabled) in [
        ("inject", f.text_injection),
        ("capture", f.host_capture),
        ("history", f.history_read),
        ("dictionary", f.dictionary_read),
        ("snippets", f.snippets_read),
        ("config", f.config_read),
    ] {
        if enabled {
            on.push(name);
        }
    }
    println!(
        "allows   {}",
        if on.is_empty() {
            "—".into()
        } else {
            on.join(" ")
        }
    );
    if f.headless {
        println!("         headless — text injection is not possible here");
    }
}

/// The one-line route/injection/timing summary that follows a transcript.
pub fn transcript_summary(t: &Transcript) -> String {
    format!(
        "route {}  {}  {}",
        t.route.as_str(),
        injection(&t.injection),
        timings(&t.timings)
    )
}

fn print_transcript(t: &Transcript) {
    println!("{}", block(t.text.as_str()));
    println!(
        "  route {}  {}  {}",
        t.route.as_str(),
        injection(&t.injection),
        timings(&t.timings)
    );
}

fn print_history(page: &HistoryPage) {
    if page.items.is_empty() {
        println!("no dictations recorded");
        return;
    }
    if let Some(total) = page.total {
        println!("{} of {total}", page.items.len());
    }
    let now = std::time::UNIX_EPOCH.elapsed().unwrap_or_default();
    let width = terminal_width().filter(|w| *w > 0).unwrap_or(80);
    for item in page.items.iter().rev() {
        let text = match item.text.as_deref() {
            // Absent and empty are different facts and must not be collapsed.
            None => "—".to_string(),
            Some("") => "(silence)".to_string(),
            Some(t) => t.to_string(),
        };
        let age = age((now.as_millis() as u64).saturating_sub(item.ts_ms));
        println!("\n{}  {age}  {}", item.id, inline(item.route.as_str()));
        print_wrapped(&text, width);
        if let Some(err) = &item.error {
            print_wrapped(&format!("! {}", inline(&err.message)), width);
        }
    }
}

fn print_wrapped(text: &str, width: usize) {
    for line in block(text).lines() {
        let mut row = String::from(" ");
        for word in line.split_whitespace() {
            if row.chars().count() + 1 + word.chars().count() > width {
                println!("{row}");
                row = String::from(" ");
            }
            row = row + " " + word;
        }
        println!("{row:2}");
    }
}

fn age(ms: u64) -> String {
    match ms / 60_000 {
        0 => "just now".into(),
        min @ 1..=59 => format!("{min} min ago"),
        min @ 60..=1439 => format!("{} h ago", min / 60),
        1440..=2879 => "1 day ago".into(),
        min => format!("{} days ago", min / 1440),
    }
}

fn terminal_width() -> Option<usize> {
    let ask = "stty size </dev/tty";
    let out = std::process::Command::new("sh").args(["-c", ask]).output();
    let size = String::from_utf8(out.ok()?.stdout).ok()?;
    size.split_whitespace().nth(1)?.parse().ok()
}

/// Print an event, one line each.
pub fn event(event: &Event, json: bool) {
    if json {
        println!("{}", serde_json::to_string(event).unwrap_or_default());
        return;
    }
    print!("{}", event_text(event));
}

/// The human-readable form of an event: every line newline-terminated, every
/// daemon-supplied string escaped so the terminal cannot be steered by it.
pub fn event_text(event: &Event) -> String {
    match event {
        Event::StateChanged { from, to, .. } => {
            format!("{:<12} {} -> {}\n", "state", from.as_str(), to.as_str())
        }
        Event::Final { transcript, .. } => format!(
            "{:<12} {}\n             {}  {}\n",
            "final",
            block(transcript.text.as_str()),
            injection(&transcript.injection),
            timings(&transcript.timings)
        ),
        Event::Partial {
            hypothesis, seq, ..
        } => {
            // Never injectable, and labelled so nobody is tempted.
            format!(
                "{:<12} [{seq}] {}\n",
                "partial?",
                inline(hypothesis.display_text())
            )
        }
        Event::InjectionResolved { outcome, .. } => {
            format!("{:<12} {}\n", "injection", injection(outcome))
        }
        Event::Error { error, .. } => format!(
            "{:<12} {} ({})\n",
            "error",
            inline(&error.message),
            error.code.as_str()
        ),
        Event::AudioLevel { rms, .. } => format!("{:<12} {rms:.2}\n", "level"),
        Event::AudioActivity { activity, .. } => format!("{:<12} {activity:?}\n", "audio"),
        Event::Unknown => format!("{:<12} (from a newer daemon)\n", "unknown"),
        Event::ContextResolved { context, .. } => format!(
            "{:<12} {}\n",
            "context",
            // The app id is derived from a window's WM_CLASS, which any
            // client can fill with terminal escape sequences.
            inline(context.as_ref().map_or("none", |c| c.app.as_str()))
        ),
    }
}

fn injection(outcome: &InjectionOutcome) -> String {
    match outcome {
        InjectionOutcome::Injected { method, chars } => {
            format!("injected {chars} chars via {}", method.as_str())
        }
        // Explicitly *not* reported as success or failure: the portal prompt
        // is still open and `injection_resolved` will settle it.
        InjectionOutcome::AwaitingConsent { backend, .. } => {
            format!("awaiting consent from {}", inline(backend))
        }
        InjectionOutcome::ConsentDenied { backend, .. } => {
            format!("consent denied by {}", inline(backend))
        }
        InjectionOutcome::Unavailable { reason, .. } => format!("unavailable: {}", inline(reason)),
        InjectionOutcome::Delivered => "delivered to caller".into(),
        InjectionOutcome::Skipped { reason } => format!("not injected ({})", reason.as_str()),
        InjectionOutcome::Failed { error } => {
            format!("injection failed: {}", inline(&error.message))
        }
        InjectionOutcome::Unknown => "unknown outcome".into(),
    }
}

fn timings(t: &StageTimings) -> String {
    let mut parts = Vec::new();
    for (name, timing) in t.stages() {
        match timing {
            StageTiming::Ran { ms } => parts.push(format!("{name} {ms:.0}ms")),
            StageTiming::Failed { ms, .. } => parts.push(format!("{name} {ms:.0}ms!")),
            // Skipped and not-reported stages are omitted rather than shown as
            // zero — the whole point of the four-state timing.
            StageTiming::Skipped { .. } | StageTiming::NotReported => {}
        }
    }
    match t.total_ms {
        Some(total) => format!("[{} = {total:.0}ms total]", parts.join(" ")),
        None => format!("[{}]", parts.join(" ")),
    }
}

fn truncate(s: &str, max: usize) -> String {
    // Flatten layout first (one row per dictation), then defuse what is left.
    let s = s.replace(['\n', '\r', '\t'], " ");
    let s = inline(&s).into_owned();
    if s.chars().count() <= max {
        return s;
    }
    let kept: String = s.chars().take(max.saturating_sub(1)).collect();
    format!("{kept}…")
}

fn human_duration(ms: u64) -> String {
    let secs = ms / 1000;
    match secs {
        0..=59 => format!("{secs}s"),
        60..=3599 => format!("{}m", secs / 60),
        _ => format!("{}h{}m", secs / 3600, (secs % 3600) / 60),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dictate_proto::{InjectMethod, SkipReason};

    #[test]
    fn awaiting_consent_is_rendered_as_pending_not_as_a_result() {
        let text = injection(&InjectionOutcome::AwaitingConsent {
            backend: "portal".into(),
            consent_id: Some("req-7".into()),
        });
        assert!(text.contains("awaiting"), "{text}");
        assert!(
            !text.contains("injected") && !text.contains("failed"),
            "a pending consent must not read as settled: {text}"
        );
    }

    #[test]
    fn delivered_reads_as_success_not_as_a_skip() {
        let text = injection(&InjectionOutcome::Delivered);
        assert!(text.contains("delivered"));
        assert!(!text.contains("not injected"));
    }

    #[test]
    fn a_skip_names_its_reason() {
        let text = injection(&InjectionOutcome::Skipped {
            reason: SkipReason::NotPermitted,
        });
        assert!(text.contains("not_permitted"), "{text}");
    }

    #[test]
    fn injected_reports_the_method_and_count() {
        let text = injection(&InjectionOutcome::Injected {
            method: InjectMethod::Paste,
            chars: 12,
        });
        assert!(text.contains("12"));
        assert!(text.contains("paste"));
    }

    #[test]
    fn skipped_stages_are_omitted_rather_than_shown_as_zero() {
        let t = StageTimings {
            capture: StageTiming::ran(50.0),
            vad: StageTiming::skipped(SkipReason::NotSupported),
            stt: StageTiming::ran(400.0),
            fmt_rules: StageTiming::NotReported,
            fmt_llm: StageTiming::skipped(SkipReason::BelowMinWords),
            inject: StageTiming::ran(60.0),
            total_ms: Some(540.0),
            audio_ms: Some(2000.0),
        };
        let line = timings(&t);
        assert!(line.contains("capture 50ms"));
        assert!(line.contains("stt 400ms"));
        assert!(line.contains("540ms total"));
        assert!(
            !line.contains("vad") && !line.contains("fmt_llm"),
            "a skipped stage must not appear as a duration: {line}"
        );
    }

    #[test]
    fn a_failed_stage_is_marked_rather_than_hidden() {
        let t = StageTimings {
            fmt_llm: StageTiming::Failed {
                ms: 3000.0,
                error: Some("timeout".into()),
            },
            ..StageTimings::default()
        };
        let line = timings(&t);
        assert!(
            line.contains("fmt_llm 3000ms!"),
            "time burned before a failure stays in the budget: {line}"
        );
    }

    #[test]
    fn truncate_keeps_short_text_intact() {
        assert_eq!(truncate("hello", 10), "hello");
        assert_eq!(truncate("hello world", 5), "hell…");
    }

    #[test]
    fn truncate_is_char_safe_on_multibyte_text() {
        // Byte-slicing here would panic; the count is in characters.
        let s = "héllo wörld ünicode";
        let out = truncate(s, 8);
        assert_eq!(out.chars().count(), 8);
    }

    #[test]
    fn newlines_are_flattened_so_a_row_stays_one_line() {
        assert_eq!(truncate("a\nb", 10), "a b");
    }

    #[test]
    fn durations_read_naturally() {
        assert_eq!(human_duration(5_000), "5s");
        assert_eq!(human_duration(120_000), "2m");
        assert_eq!(human_duration(7_200_000), "2h0m");
    }

    #[test]
    fn a_broken_formatter_is_spelled_out_in_status() {
        use dictate_proto::{FormatterHealth, FormatterStatus};
        let line = formatter_line(&FormatterStatus {
            enabled: true,
            model: Some("qwen3:14b".into()),
            health: FormatterHealth::ModelMissing,
            detail: Some("installed: gemma4:12b".into()),
        });
        assert!(
            line.contains("MODEL MISSING") && line.contains("UNFORMATTED"),
            "{line}"
        );
        assert!(
            line.contains("dictate doctor") && line.contains("gemma4:12b"),
            "{line}"
        );

        let ok = formatter_line(&FormatterStatus {
            enabled: true,
            model: Some("gemma4:12b".into()),
            health: FormatterHealth::Ok,
            detail: None,
        });
        assert_eq!(ok, "format   gemma4:12b (ok)");
    }

    #[test]
    fn the_microphone_line_says_whether_the_device_is_open_while_idle() {
        use dictate_proto::AudioStatus;
        let line = |capture_enabled, input_open, pre_roll_ms| {
            audio_line(&AudioStatus {
                capture_enabled,
                input_open,
                pre_roll_ms: Some(pre_roll_ms),
            })
        };
        assert!(line(true, true, 300).contains("OPEN while idle"));
        assert!(line(true, false, 0).contains("closed while idle"));
        assert!(line(false, false, 0).contains("audio-less"));
    }

    // ---- `tail-control-chars`: daemon-supplied text cannot steer a terminal ----

    const HOSTILE: &str = "app\x1b]0;owned\x07\x1b[2J\u{9b}31m";

    fn assert_defused(text: &str) {
        assert!(
            !text.chars().any(|c| c.is_control() && c != '\n'),
            "a control character reached the terminal: {text:?}"
        );
        assert!(
            text.contains("\\x1b"),
            "the escape should stay visible: {text:?}"
        );
    }

    #[test]
    fn tail_does_not_print_control_characters_from_the_focused_window() {
        let mut context = dictate_proto::AppContext::new(HOSTILE);
        context.title = Some(HOSTILE.into());
        let line = event_text(&Event::ContextResolved {
            session_id: dictate_proto::SessionId::from("s1".to_string()),
            context: Some(context),
        });
        assert_defused(&line);
        assert!(line.starts_with("context"), "{line:?}");
        assert_eq!(
            line.matches('\n').count(),
            1,
            "one event, one line: {line:?}"
        );
    }

    #[test]
    fn tail_defuses_errors_and_partials_and_keeps_a_final_transcripts_layout() {
        let error = event_text(&Event::Error {
            session_id: None,
            error: dictate_proto::ProtoError::new(dictate_proto::ErrorCode::Internal, HOSTILE),
        });
        assert_defused(&error);
        let partial = event_text(&Event::Partial {
            session_id: dictate_proto::SessionId::from("s1".to_string()),
            seq: 1,
            at_ms: None,
            hypothesis: format!("{HOSTILE}\nsecond line").into(),
        });
        assert_defused(&partial);
        assert_eq!(partial.matches('\n').count(), 1, "{partial:?}");
    }

    #[test]
    fn history_rows_are_defused_and_stay_one_row() {
        let row = truncate("hello\x1b[31m\nworld\r\x07", 68);
        assert!(!row.chars().any(char::is_control), "{row:?}");
        assert!(row.contains("\\x1b"));
    }

    #[test]
    fn ages_round_down_to_the_millisecond() {
        assert_eq!(age(59_999), "just now");
        assert_eq!(age(60_000), "1 min ago");
        assert_eq!(age(3_599_999), "59 min ago");
        assert_eq!(age(86_399_999), "23 h ago");
        assert_eq!(age(172_799_999), "1 day ago");
    }

    #[test]
    fn utc_minute_formats_known_instants() {
        assert_eq!(utc_minute(0), "1970-01-01 00:00");
        assert_eq!(utc_minute(1_760_000_000_000), "2025-10-09 08:53");
        // Leap day, and the last minute of a year.
        assert_eq!(utc_minute(1_709_164_800_000), "2024-02-29 00:00");
        assert_eq!(utc_minute(1_767_225_599_999), "2025-12-31 23:59");
        // Before the epoch is still a real date, not a panic.
        assert_eq!(utc_minute(-60_000), "1969-12-31 23:59");
    }

    #[test]
    fn notes_render_one_line_each_with_hostile_text_defused() {
        let note = dictate_proto::Note {
            id: 3,
            ts_ms: 0,
            text: "buy milk\x1b[2J\nsecond line".into(),
            word_count: 4,
        };
        // `print_notes` writes to stdout; the row builder it shares is
        // `truncate`, so pin the properties that matter on that path.
        let first = note.text.lines().next().unwrap();
        let row = truncate(first, 72);
        assert!(!row.chars().any(char::is_control), "{row:?}");
        assert!(row.contains("\\x1b"));
    }
}
