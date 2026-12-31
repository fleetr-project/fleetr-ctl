//! Streaming commands: `get -w`, `describe -w`, `audit --follow` and `logs -f`.
//!
//! Still sans-IO: [`stream`] never prints, sleeps or reads signals. The caller passes
//!
//! * `emit`, called once per output line (with its trailing newline); returning
//!   [`Flow::Stop`] ends the stream cleanly. The binary returns `Stop` when stdout is
//!   closed (SIGPIPE / `EPIPE`, e.g. `| head`), and flushes after each line.
//! * `idle`, called after every poll; the binary sleeps for the poll interval there and
//!   returns [`Flow::Stop`] once Ctrl-C was seen. Tests use it to drive writes between
//!   polls, so no sleeps or threads are involved.
//!
//! One-shot commands do not go through here: [`crate::run`] is unchanged and returns one
//! `String`. A stream is the initial state followed by every later change, resumed from the
//! revision of the initial read, so nothing is missed or repeated in between. If the cursor
//! is compacted away (the consumer fell behind), the stream ends with the `TooOld` error
//! naming the oldest readable revision; it never resyncs silently.
//!
//! `logs -f` has no revision cursor to resume from: the agent log route serves a bounded
//! snapshot, so it polls that snapshot (paced by `idle`, like the other streams) and prints
//! only the part that extends what was already shown. That keeps the agent/API wire unchanged
//! at the cost of re-fetching the snapshot each poll. When a snapshot does not extend the
//! previous one (container restart, rotation, or the snapshot cap sliding past what was
//! shown), the stream says so and re-shows the current output rather than silently dropping
//! or repeating lines; a snapshot whose tail still overlaps the previous one by at least
//! half is aligned on that overlap, so the common cap-slide case repeats nothing.

use crate::{
    audit_line, audit_table, audit_widths, check_tail, column_cell, describe_render,
    describe_value, object_table, tail_lines, Client,
};
use crate::{columns, event_json, event_type, kind_name, Cli, Command, Error, Output};
use fleetr_api::api::{Error as ApiError, Event, EventType};
use fleetr_api::types::Kind;
use serde_json::{json, Value};

/// Whether the stream should go on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Flow {
    Continue,
    Stop,
}

/// True for the commands that must go through [`stream`] instead of [`crate::run`].
pub fn is_streaming(cli: &Cli) -> bool {
    matches!(
        cli.command,
        Command::Get { watch: true, .. }
            | Command::Describe { watch: true, .. }
            | Command::Audit { follow: true, .. }
            | Command::Logs { follow: true, .. }
    )
}

/// Run a streaming command until `emit` or `idle` says [`Flow::Stop`], or an error occurs.
pub fn stream(
    cli: Cli,
    client: &dyn Client,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    match cli.command {
        Command::Get {
            kind,
            ref name,
            watch: true,
            ..
        } => watch_objects(client, kind, name.as_deref(), cli.output, emit, idle),
        Command::Describe {
            kind,
            ref name,
            events,
            all_events,
            ref exclude_reason,
            watch: true,
        } => watch_describe(
            client,
            kind,
            name,
            events,
            all_events,
            exclude_reason,
            cli.output,
            emit,
            idle,
        ),
        Command::Audit {
            from_rev,
            ref exclude_reason,
            follow: true,
        } => follow_audit(client, from_rev, exclude_reason, cli.output, emit, idle),
        Command::Logs {
            ref pod,
            follow: true,
            tail,
            ..
        } => follow_logs(client, pod, tail, cli.output, emit, idle),
        _ => Err(Error::Manifest(
            "this command does not stream; use `run`".into(),
        )),
    }
}

/// Poll loop shared by both commands: `print` renders the events of one poll.
fn follow(
    client: &dyn Client,
    kind: Option<Kind>,
    mut cursor: u64,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
    mut keep: impl FnMut(&Event) -> bool,
    mut render: impl FnMut(&Event) -> String,
) -> Result<(), Error> {
    loop {
        let (events, next) = client.events_after(kind, Some(cursor))?;
        cursor = next;
        for e in events.iter().filter(|e| keep(e)) {
            if emit(&render(e)) == Flow::Stop {
                return Ok(());
            }
        }
        if idle() == Flow::Stop {
            return Ok(());
        }
    }
}

fn watch_objects(
    client: &dyn Client,
    kind: Kind,
    name: Option<&str>,
    output: Output,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    let (mut objs, rev) = client.list_with_rev(kind)?;
    if let Some(n) = name {
        objs.retain(|o| o["metadata"]["name"] == n);
        if objs.is_empty() {
            return Err(Error::Api(ApiError::NotFound));
        }
    }
    match output {
        Output::Table => {
            if emit(&object_table(kind, &objs)) == Flow::Stop {
                return Ok(());
            }
        }
        Output::Json => {
            for o in &objs {
                let line = json!({
                    "type": "snapshot",
                    "rev": o["metadata"]["resourceVersion"],
                    "kind": kind_name(kind),
                    "name": o["metadata"]["name"],
                    "object": o,
                });
                if emit(&jsonl(&line)) == Flow::Stop {
                    return Ok(());
                }
            }
        }
    }
    follow(
        client,
        Some(kind),
        rev,
        emit,
        idle,
        |e| name.is_none_or(|n| e.name == n),
        |e| match output {
            Output::Table => change_line(kind, e),
            Output::Json => jsonl(&json!({
                "type": event_type(e),
                "rev": e.rev,
                "kind": e.kind.map(kind_name),
                "name": e.name,
                "object": event_object(e),
            })),
        },
    )
}

/// The event's object as JSON (`null` for deletes; the API guarantees valid JSON).
fn event_object(e: &Event) -> Option<Value> {
    e.object
        .as_deref()
        .and_then(|s| serde_json::from_str(s).ok())
}

/// `rev 7 put pod/web-1 PHASE=Running READY=true NODE=n1` / `rev 8 delete pod/web-1`.
fn change_line(kind: Kind, e: &Event) -> String {
    let mut line = format!(
        "rev {} {} {}/{}",
        e.rev,
        event_type(e),
        kind_name(kind),
        e.name
    );
    if let Some(obj) = event_object(e) {
        let obj = &obj;
        for (head, pointer) in columns(kind) {
            if !matches!(*head, "NAME" | "REV") {
                line += &format!(" {head}={}", column_cell(head, pointer, obj));
            }
        }
    }
    line + "\n"
}

/// `describe -w`: the one-shot describe print, then a full re-print (headed by
/// `--- rev N ---`, the revision that caused it) on every change to the object.
/// The history is accumulated from the event stream itself, so each re-print is
/// consistent with the revision in its header and no extra reads are needed.
/// Deletion is printed and ends the stream (a same-name recreation is a new
/// object; re-run to watch it), as does starting on an already-deleted object,
/// whose history is printed once. An object that never existed is `NotFound`,
/// exactly like the one-shot form. `-o json` prints one JSON object per print
/// (`{"type":"describe","rev":N,...}`, the one-shot fields plus `type`/`rev`).
#[allow(clippy::too_many_arguments)]
fn watch_describe(
    client: &dyn Client,
    kind: Kind,
    name: &str,
    events: usize,
    all_events: bool,
    exclude_reason: &[String],
    output: Output,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    // The snapshot and its revision come from one read; the history is capped to
    // that revision so nothing is shown twice when the poll below resumes there.
    let (objs, mut cursor) = client.list_with_rev(kind)?;
    let mut obj = objs.into_iter().find(|o| o["metadata"]["name"] == name);
    let (past, _) = client.events_after(Some(kind), None)?;
    let mut history: Vec<Event> = past
        .into_iter()
        .filter(|e| e.name == name && e.rev <= cursor)
        .collect();
    if obj.is_none() && history.is_empty() {
        return Err(Error::Api(ApiError::NotFound));
    }
    let print = |obj: Option<&Value>, history: &[Event], rev: u64, header: bool| -> String {
        match output {
            Output::Table => {
                let body = describe_render(
                    kind,
                    name,
                    obj,
                    history,
                    events,
                    all_events,
                    exclude_reason,
                    output,
                );
                if header {
                    format!("--- rev {rev} ---\n{body}")
                } else {
                    body
                }
            }
            Output::Json => {
                let mut v =
                    describe_value(kind, name, obj, history, events, all_events, exclude_reason);
                v["type"] = json!("describe");
                v["rev"] = json!(rev);
                jsonl(&v)
            }
        }
    };
    if emit(&print(obj.as_ref(), &history, cursor, false)) == Flow::Stop {
        return Ok(());
    }
    if obj.is_none() {
        // Already deleted: the history above is the whole answer.
        return Ok(());
    }
    loop {
        if idle() == Flow::Stop {
            return Ok(());
        }
        let (batch, next) = client.events_after(Some(kind), Some(cursor))?;
        cursor = next;
        let mut matching: Vec<Event> = batch.into_iter().filter(|e| e.name == name).collect();
        // Deletion ends the stream wherever it falls in the batch: a same-name
        // recreation later in the same poll is a new object, not a continuation,
        // so nothing after the first Delete is applied, printed or watched.
        if let Some(i) = matching
            .iter()
            .position(|e| e.event_type == EventType::Delete)
        {
            matching.truncate(i + 1);
        }
        let Some(last) = matching.last() else {
            continue;
        };
        let (rev, deleted) = (last.rev, last.event_type == EventType::Delete);
        for e in &matching {
            match e.event_type {
                EventType::Delete => obj = None,
                // A denial changed no object; it only joins the history.
                EventType::Denied => {}
                EventType::Put => {
                    if let Some(o) = event_object(e) {
                        obj = Some(o);
                    }
                }
            }
        }
        history.extend(matching);
        if emit(&print(obj.as_ref(), &history, rev, true)) == Flow::Stop {
            return Ok(());
        }
        if deleted {
            return Ok(());
        }
    }
}

fn follow_audit(
    client: &dyn Client,
    from_rev: Option<u64>,
    exclude_reason: &[String],
    output: Output,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    let keep = |e: &Event| {
        e.audit
            .reason
            .as_deref()
            .is_none_or(|r| !exclude_reason.iter().any(|x| x == r))
    };
    // The cursor comes from the same read as the first batch, so no event falls between.
    let (events, cursor) = client.events_after(None, from_rev)?;
    let events: Vec<Event> = events.into_iter().filter(|e| keep(e)).collect();
    let first = match output {
        Output::Table => audit_table(&events),
        Output::Json => events.iter().map(|e| jsonl(&event_json(e))).collect(),
    };
    if emit(&first) == Flow::Stop {
        return Ok(());
    }
    // Streamed rows reuse the initial batch's column widths, so they line up
    // with it; a longer cell later widens its column from that row on.
    let mut widths = audit_widths(&events);
    follow(client, None, cursor, emit, idle, keep, |e| match output {
        Output::Table => audit_line(e, &mut widths),
        Output::Json => jsonl(&event_json(e)),
    })
}

fn follow_logs(
    client: &dyn Client,
    pod: &str,
    tail: Option<usize>,
    output: Output,
    emit: &mut dyn FnMut(&str) -> Flow,
    idle: &mut dyn FnMut() -> Flow,
) -> Result<(), Error> {
    check_tail(tail)?;
    let mut out = LogOutput::new(pod, output);
    // `--tail` trims what is shown from a snapshot (the initial one, and a
    // resync re-show below); `seen` keeps the full snapshot so alignment of
    // later polls is unchanged, and new lines print as they arrive.
    let mut seen = client.logs(pod, &fleetr_api::http::LogQuery::default())?;
    if out.text(tail_lines(&seen, tail), emit) == Flow::Stop {
        return Ok(());
    }
    loop {
        if idle() == Flow::Stop {
            out.finish(emit);
            return Ok(());
        }
        let current = match client.logs(pod, &fleetr_api::http::LogQuery::default()) {
            Ok(current) => current,
            Err(e) => {
                // The Pod was deleted, its logs were reclaimed, or the agent became
                // unreachable: say which and end, instead of polling a dead Pod forever
                // or silently missing whatever a same-name replacement writes.
                out.marker(
                    "ended",
                    &format!("logs for pod {pod} are no longer available ({e}); stopping follow"),
                    emit,
                );
                return Ok(());
            }
        };
        if current != seen {
            match new_log_output(&seen, &current) {
                Some(new) => {
                    if out.text(new, emit) == Flow::Stop {
                        return Ok(());
                    }
                }
                None => {
                    if out.marker(
                        "resync",
                        "log output changed without extending what was shown (container \
                         restarted or output rotated); showing the current output, which \
                         may repeat lines already shown",
                        emit,
                    ) == Flow::Stop
                    {
                        return Ok(());
                    }
                    if out.text(tail_lines(&current, tail), emit) == Flow::Stop {
                        return Ok(());
                    }
                }
            }
            seen = current;
        }
    }
}

/// The part of `current` not already shown in `seen`, when it can be identified: the
/// suffix when `current` extends `seen`, or the suffix after a tail overlap of at least
/// half of `seen` (the snapshot cap sliding forward, marker line included; an overlap
/// covering all of `current` means nothing new was written, so the suffix is empty).
/// `None` when the two snapshots cannot be aligned that confidently.
fn new_log_output<'a>(seen: &str, current: &'a str) -> Option<&'a str> {
    if let Some(new) = current.strip_prefix(seen) {
        return Some(new);
    }
    // A shared first line is the snapshot's truncation marker, not container output:
    // align the bodies after it, since the marker itself never slides. The same goes
    // for a marker line only `current` has — the snapshot crossing the cap for the
    // first time gains the marker `seen` never had, so align `seen` against the body
    // after it. A marker-shaped line already in `seen` is container output, not the
    // snapshot's marker, and is left alone.
    let (seen, current) = match (seen.find('\n'), current.find('\n')) {
        (Some(a), Some(b)) if seen[..=a] == current[..=b] => (&seen[a + 1..], &current[b + 1..]),
        (_, Some(b))
            if current[..=b].starts_with("[fleetr: ")
                && current[..=b].ends_with("]\n")
                && !seen.contains(&current[..=b]) =>
        {
            (seen, &current[b + 1..])
        }
        _ => (seen, current),
    };
    if seen.is_empty() || current.is_empty() {
        return None;
    }
    // An alignment at `pos` in the first half of `seen` means the suffix `seen[pos..]`
    // is a prefix of `current`: the overlap is at least half of `seen`, and the
    // earliest such `pos` is the longest such overlap. It must also cover the anchor,
    // the first line of `current` (capped, for one very long line), which an overlap
    // shorter than the anchor cannot contain. A KMP scan of `seen` against the prefix
    // of `current` finds that longest overlap in linear time even when the output
    // repeats identical lines; its prefix-function chain then enumerates every
    // shorter overlap, longest first, so the first candidate meeting the half and
    // anchor bounds on a char boundary is exactly the earliest alignment.
    let mut anchor_end = current.find('\n').map_or(current.len(), |i| i + 1).min(128);
    while !current.is_char_boundary(anchor_end) {
        anchor_end -= 1;
    }
    // An overlap cannot exceed either snapshot, so only this much of `current` can
    // ever be the pattern.
    let pattern = &current.as_bytes()[..seen.len().min(current.len())];
    // Prefix function: `pi[i]` is the longest proper prefix of `pattern[..=i]` that
    // is also a suffix of it.
    let mut pi = vec![0usize; pattern.len()];
    let mut matched = 0usize;
    for i in 1..pattern.len() {
        while matched > 0 && pattern[matched] != pattern[i] {
            matched = pi[matched - 1];
        }
        if pattern[matched] == pattern[i] {
            matched += 1;
        }
        pi[i] = matched;
    }
    // Scan `seen`: `matched` is the longest prefix of `pattern` ending at the byte
    // just read. A full match that does not end at the last byte falls back along
    // `pi` so the scan can continue; one ending there is kept as the candidate.
    matched = 0;
    for (i, &byte) in seen.as_bytes().iter().enumerate() {
        while matched > 0 && pattern[matched] != byte {
            matched = pi[matched - 1];
        }
        if pattern[matched] == byte {
            matched += 1;
        }
        if matched == pattern.len() && i + 1 < seen.len() {
            matched = pi[matched - 1];
        }
    }
    let min_overlap = anchor_end.max(seen.len() - seen.len() / 2);
    let mut overlap = matched;
    loop {
        if overlap < min_overlap {
            return None;
        }
        if current.is_char_boundary(overlap) {
            return Some(&current[overlap..]);
        }
        overlap = pi[overlap - 1];
    }
}

/// Renders followed log output: raw text as it arrives, or one JSON object per line
/// (`{"type":"log","pod":...,"line":...}`, plus `resync`/`ended` marker objects),
/// matching the JSON-lines shape of `get -w`. A partial last line is held back in JSON
/// mode until its newline arrives (or the stream ends), so a line is never split.
struct LogOutput<'a> {
    pod: &'a str,
    output: Output,
    /// JSON mode only: text after the last newline seen so far.
    pending: String,
    /// Table mode only: whether the next marker starts on its own line.
    at_line_start: bool,
}

impl<'a> LogOutput<'a> {
    fn new(pod: &'a str, output: Output) -> Self {
        LogOutput {
            pod,
            output,
            pending: String::new(),
            at_line_start: true,
        }
    }

    fn text(&mut self, text: &str, emit: &mut dyn FnMut(&str) -> Flow) -> Flow {
        match self.output {
            Output::Table => {
                if text.is_empty() {
                    return Flow::Continue;
                }
                self.at_line_start = text.ends_with('\n');
                emit(text)
            }
            Output::Json => {
                self.pending += text;
                while let Some(i) = self.pending.find('\n') {
                    let line: String = self.pending.drain(..=i).collect();
                    let line = line.strip_suffix('\n').unwrap_or(&line);
                    if emit(&jsonl(&json!({
                        "type": "log",
                        "pod": self.pod,
                        "line": line,
                    }))) == Flow::Stop
                    {
                        return Flow::Stop;
                    }
                }
                Flow::Continue
            }
        }
    }

    fn marker(&mut self, kind: &str, message: &str, emit: &mut dyn FnMut(&str) -> Flow) -> Flow {
        match self.output {
            Output::Table => {
                let prefix = if self.at_line_start { "" } else { "\n" };
                self.at_line_start = true;
                emit(&format!("{prefix}[fleetr: {message}]\n"))
            }
            Output::Json => {
                if self.finish(emit) == Flow::Stop {
                    return Flow::Stop;
                }
                emit(&jsonl(&json!({
                    "type": kind,
                    "pod": self.pod,
                    "message": message,
                })))
            }
        }
    }

    /// Flush a held-back partial line (JSON mode) at the end of the stream.
    fn finish(&mut self, emit: &mut dyn FnMut(&str) -> Flow) -> Flow {
        if self.pending.is_empty() {
            return Flow::Continue;
        }
        let line = std::mem::take(&mut self.pending);
        emit(&jsonl(&json!({
            "type": "log",
            "pod": self.pod,
            "line": line,
        })))
    }
}

fn jsonl(v: &Value) -> String {
    v.to_string() + "\n"
}

#[cfg(test)]
mod tests {
    use super::new_log_output;

    /// The pre-KMP alignment, kept as the semantic reference: anchor on the first
    /// line of `current` and retry `starts_with` at every occurrence in `seen`.
    fn reference<'a>(seen: &str, current: &'a str) -> Option<&'a str> {
        if let Some(new) = current.strip_prefix(seen) {
            return Some(new);
        }
        let (seen, current) = match (seen.find('\n'), current.find('\n')) {
            (Some(a), Some(b)) if seen[..=a] == current[..=b] => {
                (&seen[a + 1..], &current[b + 1..])
            }
            (_, Some(b))
                if current[..=b].starts_with("[fleetr: ")
                    && current[..=b].ends_with("]\n")
                    && !seen.contains(&current[..=b]) =>
            {
                (seen, &current[b + 1..])
            }
            _ => (seen, current),
        };
        if seen.is_empty() || current.is_empty() {
            return None;
        }
        let mut anchor_end = current.find('\n').map_or(current.len(), |i| i + 1).min(128);
        while !current.is_char_boundary(anchor_end) {
            anchor_end -= 1;
        }
        let anchor = &current[..anchor_end];
        let mut from = 0;
        while from <= seen.len() / 2 {
            let pos = from + seen[from..].find(anchor)?;
            if pos > seen.len() / 2 {
                return None;
            }
            let overlap = seen.len() - pos;
            if overlap <= current.len() && current.starts_with(&seen[pos..]) {
                return Some(&current[overlap..]);
            }
            from = pos + 1;
            while from < seen.len() && !seen.is_char_boundary(from) {
                from += 1;
            }
        }
        None
    }

    #[test]
    fn overlap_alignment_matches_the_reference_scan_on_small_inputs() {
        // Every pairing of short snapshots built from repeated, multi-byte and
        // marker-shaped fragments must align exactly as the reference scan did,
        // including which alignment wins and where no alignment is confident.
        let fragments = ["a\n", "b\n", "aa", "\u{e9}\n", "[fleetr: x]\n", ""];
        let mut snapshots = vec![String::new()];
        for _ in 0..3 {
            let grown: Vec<String> = snapshots
                .iter()
                .flat_map(|s| fragments.iter().map(move |f| format!("{s}{f}")))
                .collect();
            snapshots.extend(grown);
        }
        snapshots.sort();
        snapshots.dedup();
        for seen in &snapshots {
            for current in &snapshots {
                assert_eq!(
                    new_log_output(seen, current),
                    reference(seen, current),
                    "seen={seen:?} current={current:?}"
                );
            }
        }
    }

    #[test]
    fn repeated_identical_lines_align_on_the_earliest_valid_overlap() {
        // The whole of `seen` does not prefix `current` (the tenth line differs),
        // so the earliest valid alignment drops one repeated line; a later one
        // would repeat a line already shown.
        let seen = "x\n".repeat(10);
        let current = format!("{}new\n", "x\n".repeat(9));
        assert_eq!(new_log_output(&seen, &current), Some("new\n"));
    }

    #[test]
    fn a_large_repeated_line_snapshot_aligns_in_the_normal_test_run() {
        // 20k identical lines: retrying `starts_with` at every anchor occurrence
        // would compare most of the snapshot thousands of times over.
        let seen = "tick\n".repeat(20_000);
        let current = format!("{}done\n", "tick\n".repeat(19_999));
        assert_eq!(new_log_output(&seen, &current), Some("done\n"));
    }

    #[test]
    fn an_overlap_shorter_than_half_of_seen_or_the_anchor_does_not_align() {
        // Only the last line overlaps, well under half of `seen`.
        assert_eq!(new_log_output("a\nb\nc\nd\n", "d\ne\n"), None);
        // The suffix of `seen` prefixes `current` for 6 of 8 bytes, but the
        // anchor (the whole first line) never occurs in `seen`.
        assert_eq!(new_log_output("zz012345", "0123456789\nnew\n"), None);
    }
}
