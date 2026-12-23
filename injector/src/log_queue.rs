//! Bounded FIFO queue that carries log lines from worker threads to the UI
//! thread. Kept free of Win32 imports so it can be unit-tested in isolation.

use std::collections::VecDeque;

/// Maximum number of queued log lines kept while the UI thread is busy.
pub const MAX_PENDING_LOG_LINES: usize = 512;

/// Maximum size of a single retained log line, in UTF-8 bytes. Longer lines
/// are truncated on a UTF-8 character boundary.
pub const MAX_LOG_LINE_BYTES: usize = 8 * 1024;

/// Maximum total bytes of queued log payload, including the CRLF appended to
/// every line when a batch is drained. Bounds both queue memory and the
/// single-batch `String` allocated by [`LogQueue::take_batch`].
pub const MAX_PENDING_LOG_BYTES: usize = 256 * 1024;

/// Bytes reserved inside [`MAX_PENDING_LOG_BYTES`] for the one-line
/// truncation/drop notice that [`LogQueue::take_batch`] may append, so the
/// drained batch (payload + notice) never exceeds the byte budget.
pub const NOTICE_RESERVE_BYTES: usize = 256;

/// Prefix of the truncation/drop notice line emitted by a drain.
pub const NOTICE_PREFIX: &str = "[UI日志] ";

const CRLF_LEN: usize = 2;

// A truncated line plus the largest possible drain notice must always fit in
// an empty queue.
const _: () =
    assert!(MAX_LOG_LINE_BYTES + CRLF_LEN <= MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES);

#[derive(Debug, Default)]
pub struct LogQueue {
    lines: VecDeque<String>,
    bytes: usize,
    dropped: usize,
    truncated: usize,
    /// Counter values already reported by a drain notice.
    reported_dropped: usize,
    reported_truncated: usize,
    /// Once closed, late pushes are ignored. Already enqueued lines stay
    /// drainable so the UI thread can flush them before destroying its window.
    closed: bool,
}

impl LogQueue {
    pub const fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            truncated: 0,
            reported_dropped: 0,
            reported_truncated: 0,
            closed: false,
        }
    }

    /// Stop accepting new lines. Lines already enqueued remain drainable by
    /// [`Self::take_batch`] so the UI thread can flush them before closing its
    /// window; pushes after this call are ignored without touching any window
    /// handle or counter. Idempotent; [`Self::clear`] does not reopen the queue.
    pub fn close(&mut self) {
        self.closed = true;
    }

    /// Whether [`Self::close`] has been called.
    pub fn is_closed(&self) -> bool {
        self.closed
    }

    /// Append a log message. Multi-line messages are split into one queued
    /// line per source line (`\n` or `\r\n`; a trailing newline terminates the
    /// last line instead of adding a blank one), so a long multi-line result
    /// is not cut off after the first [`MAX_LOG_LINE_BYTES`].
    ///
    /// Each resulting line longer than [`MAX_LOG_LINE_BYTES`] is cut on a
    /// UTF-8 character boundary and counted in [`Self::truncated`]. Oldest
    /// lines are evicted to respect the line and byte budgets; each eviction
    /// is counted in [`Self::dropped`].
    pub fn push(&mut self, line: impl AsRef<str>) {
        if self.closed {
            return;
        }
        let src = line.as_ref();
        let mut rest = src;
        loop {
            match rest.find('\n') {
                Some(pos) => {
                    let segment = &rest[..pos];
                    self.push_line(segment.strip_suffix('\r').unwrap_or(segment));
                    rest = &rest[pos + 1..];
                }
                None => {
                    // A trailing newline leaves an empty tail that only
                    // terminates the previous line; skip it.
                    if !(rest.is_empty() && src.ends_with('\n')) {
                        self.push_line(rest.strip_suffix('\r').unwrap_or(rest));
                    }
                    break;
                }
            }
        }
    }

    fn push_line(&mut self, src: &str) {
        let (text, was_truncated) = if src.len() > MAX_LOG_LINE_BYTES {
            let end = floor_char_boundary(src, MAX_LOG_LINE_BYTES);
            let mut cut = String::with_capacity(end);
            cut.push_str(&src[..end]);
            (cut, true)
        } else {
            (src.to_owned(), false)
        };
        if was_truncated {
            self.truncated += 1;
        }
        let cost = text.len() + CRLF_LEN;
        while !self.lines.is_empty()
            && (self.lines.len() >= MAX_PENDING_LOG_LINES
                || self.bytes + cost > MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES)
        {
            self.evict_oldest();
        }
        self.bytes += cost;
        self.lines.push_back(text);
    }

    fn evict_oldest(&mut self) {
        if let Some(old) = self.lines.pop_front() {
            self.bytes -= old.len() + CRLF_LEN;
            self.dropped += 1;
        }
    }

    pub fn pop(&mut self) -> Option<String> {
        let line = self.lines.pop_front()?;
        self.bytes -= line.len() + CRLF_LEN;
        Some(line)
    }

    /// Remove every pending line and format them for the edit control,
    /// appending CRLF to each line. Empty when nothing is queued and there is
    /// nothing new to report. The output, including any notice line, is
    /// bounded by [`MAX_PENDING_LOG_BYTES`].
    ///
    /// If lines were truncated or evicted since the previous drain notice, a
    /// single [`NOTICE_PREFIX`] line with those counts is appended once and
    /// the counters are marked reported, so the next drain does not repeat it.
    pub fn take_batch(&mut self) -> String {
        let new_truncated = self.truncated - self.reported_truncated;
        let new_dropped = self.dropped - self.reported_dropped;
        let notice = format_notice(new_truncated, new_dropped);
        if self.lines.is_empty() && notice.is_empty() {
            return String::new();
        }
        self.reported_truncated = self.truncated;
        self.reported_dropped = self.dropped;
        let mut batch = String::with_capacity(self.bytes + notice.len());
        while let Some(line) = self.lines.pop_front() {
            batch.push_str(&line);
            batch.push_str("\r\n");
        }
        batch.push_str(&notice);
        self.bytes = 0;
        // Do not keep a large ring-buffer allocation around after draining.
        self.lines.shrink_to_fit();
        batch
    }

    /// Drop every pending line. The boundary is "enqueued before this call":
    /// lines whose `push` finished before `clear` acquired the queue are
    /// removed, while a `push` that runs afterwards is accepted normally and
    /// shown on the next drain. Unreported truncation/drop events from before
    /// the clear are marked reported too, so a stale notice cannot reappear
    /// after the user cleared the log; the cumulative counters stay readable
    /// and events after the clear are reported normally on the next drain.
    /// Clearing a closed queue empties it and leaves it closed.
    pub fn clear(&mut self) {
        self.lines.clear();
        self.bytes = 0;
        self.lines.shrink_to_fit();
        self.reported_dropped = self.dropped;
        self.reported_truncated = self.truncated;
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Queued payload bytes, including the CRLF appended to each line.
    pub fn pending_bytes(&self) -> usize {
        self.bytes
    }

    /// Number of oldest lines discarded because the queue was full.
    pub fn dropped(&self) -> usize {
        self.dropped
    }

    /// Number of lines shortened because they exceeded the per-line budget.
    pub fn truncated(&self) -> usize {
        self.truncated
    }

    #[cfg(test)]
    fn slot_capacity(&self) -> usize {
        self.lines.capacity()
    }
}

/// Largest UTF-8 character boundary at or below `max_bytes`.
fn floor_char_boundary(s: &str, max_bytes: usize) -> usize {
    let mut end = max_bytes.min(s.len());
    while end > 0 && !s.is_char_boundary(end) {
        end -= 1;
    }
    end
}

/// Build the one-line truncation/drop notice for events since the previous
/// notice. Bounded by [`NOTICE_RESERVE_BYTES`]; empty when nothing to report.
fn format_notice(truncated: usize, dropped: usize) -> String {
    if truncated == 0 && dropped == 0 {
        return String::new();
    }
    let mut out = String::from(NOTICE_PREFIX);
    if truncated > 0 {
        out.push_str(&format!(
            "已截断 {truncated} 行（单行上限 {MAX_LOG_LINE_BYTES} 字节）"
        ));
        if dropped > 0 {
            out.push('；');
        }
    }
    if dropped > 0 {
        out.push_str(&format!("已丢弃 {dropped} 行最旧日志"));
    }
    out.push_str("。\r\n");
    out
}

/// Validate the result of `SetTimer` used to drain the UI log queue.
///
/// `SetTimer` returns 0 when the timer could not be armed; without a drain
/// timer queued lines would never reach the edit control, so callers must
/// report the failure and exit safely instead of running with a stuck queue.
pub fn validate_drain_timer(timer_id: usize) -> Result<usize, String> {
    if timer_id == 0 {
        Err("日志排空定时器创建失败，队列中的日志将无法显示".to_string())
    } else {
        Ok(timer_id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Split a drained batch into payload and the trailing notice line.
    fn split_notice(batch: &str) -> (&str, Option<&str>) {
        match batch.rfind(NOTICE_PREFIX) {
            Some(idx) if idx == 0 || batch.as_bytes()[idx - 1] == b'\n' => {
                (&batch[..idx], Some(&batch[idx..]))
            }
            _ => (batch, None),
        }
    }

    #[test]
    fn push_and_pop_keep_fifo_order() {
        let mut q = LogQueue::new();
        assert!(q.is_empty());
        q.push("first");
        q.push(String::from("second"));
        assert_eq!(q.len(), 2);
        assert_eq!(q.pop().as_deref(), Some("first"));
        assert_eq!(q.pop().as_deref(), Some("second"));
        assert_eq!(q.pop(), None);
        assert!(q.is_empty());
        assert_eq!(q.dropped(), 0);
    }

    #[test]
    fn queue_is_bounded_and_drops_oldest_lines() {
        let mut q = LogQueue::new();
        for i in 0..MAX_PENDING_LOG_LINES + 3 {
            q.push(format!("line {i}"));
        }
        assert_eq!(q.len(), MAX_PENDING_LOG_LINES);
        assert_eq!(q.dropped(), 3);
        assert_eq!(q.pop().as_deref(), Some("line 3"));
        assert_eq!(q.pop().as_deref(), Some("line 4"));
    }

    #[test]
    fn clear_drops_pending_lines_without_touching_counter() {
        let mut q = LogQueue::new();
        q.push("pending");
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.pop(), None);
    }

    #[test]
    fn take_batch_formats_pending_lines_once() {
        let mut q = LogQueue::new();
        q.push("first");
        q.push(String::from("second"));
        assert_eq!(q.take_batch(), "first\r\nsecond\r\n");
        assert!(q.is_empty());
        // The next timer tick sees nothing left to append.
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn cleared_pending_lines_do_not_reappear_on_next_drain() {
        let mut q = LogQueue::new();
        q.push("stale one");
        q.push("stale two");
        q.clear();
        assert_eq!(q.take_batch(), "");
        // New lines queued after Clear still show up normally.
        q.push("fresh");
        assert_eq!(q.take_batch(), "fresh\r\n");
    }

    #[test]
    fn overflowing_queue_drains_only_newest_bounded_lines() {
        let mut q = LogQueue::new();
        for i in 0..MAX_PENDING_LOG_LINES + 2 {
            q.push(format!("line {i}"));
        }
        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(payload.starts_with("line 2\r\n"));
        assert!(payload.ends_with(&format!("line {}\r\n", MAX_PENDING_LOG_LINES + 1)));
        assert_eq!(payload.lines().count(), MAX_PENDING_LOG_LINES);
        let notice = notice.expect("drop notice expected");
        assert!(notice.contains("已丢弃 2 行"), "notice: {notice}");
        assert!(!notice.contains("已截断"), "notice: {notice}");
        // No duplicate notice on the next drain.
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn simulated_timer_failure_reports_actionable_error() {
        let err = validate_drain_timer(0).unwrap_err();
        assert!(err.contains("日志"), "unexpected error: {err}");
        assert!(err.contains("定时器"), "unexpected error: {err}");
    }

    #[test]
    fn armed_timer_returns_its_id() {
        assert_eq!(validate_drain_timer(7), Ok(7));
        assert_eq!(validate_drain_timer(usize::MAX), Ok(usize::MAX));
    }

    #[test]
    fn line_at_budget_is_kept_and_one_byte_over_is_truncated() {
        let mut q = LogQueue::new();
        let exact = "a".repeat(MAX_LOG_LINE_BYTES);
        q.push(exact.as_str());
        assert_eq!(q.truncated(), 0);
        assert_eq!(q.len(), 1);
        assert_eq!(q.pending_bytes(), MAX_LOG_LINE_BYTES + 2);

        let over = "b".repeat(MAX_LOG_LINE_BYTES + 1);
        q.push(over.as_str());
        assert_eq!(q.len(), 2);
        assert_eq!(q.truncated(), 1);
        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        let lens: Vec<usize> = payload.lines().map(str::len).collect();
        assert_eq!(lens, vec![MAX_LOG_LINE_BYTES, MAX_LOG_LINE_BYTES]);
        let notice = notice.expect("truncation notice expected");
        assert!(notice.contains("已截断 1 行"), "notice: {notice}");
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
    }

    #[test]
    fn oversized_line_truncates_on_utf8_boundary() {
        // 8190 ASCII bytes then a 3-byte character straddles the 8192 limit.
        let mut line = "a".repeat(MAX_LOG_LINE_BYTES - 2);
        line.push('中');
        line.push_str("tail");
        let mut q = LogQueue::new();
        q.push(line);
        assert_eq!(q.truncated(), 1);
        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(notice.unwrap().contains("已截断 1 行"));
        let kept = payload.strip_suffix("\r\n").unwrap();
        assert_eq!(kept.len(), MAX_LOG_LINE_BYTES - 2);
        assert_eq!(kept, "a".repeat(MAX_LOG_LINE_BYTES - 2));

        // A 4-byte emoji straddling the boundary is also backed off.
        let mut line2 = "b".repeat(MAX_LOG_LINE_BYTES - 1);
        line2.push('🚀');
        let mut q2 = LogQueue::new();
        q2.push(line2);
        let batch2 = q2.take_batch();
        let (payload2, notice2) = split_notice(&batch2);
        assert!(notice2.unwrap().contains("已截断 1 行"));
        assert_eq!(
            payload2.strip_suffix("\r\n").unwrap().len(),
            MAX_LOG_LINE_BYTES - 1
        );

        // A multi-byte char that ends exactly on the budget is kept whole.
        let mut line3 = "c".repeat(MAX_LOG_LINE_BYTES - 3);
        line3.push('中');
        let mut q3 = LogQueue::new();
        q3.push(line3);
        let batch3 = q3.take_batch();
        let (payload3, notice3) = split_notice(&batch3);
        assert!(notice3.is_none());
        let kept3 = payload3.strip_suffix("\r\n").unwrap();
        assert_eq!(kept3.len(), MAX_LOG_LINE_BYTES);
        assert!(kept3.ends_with('中'));
        assert_eq!(q3.truncated(), 0);
    }

    #[test]
    fn byte_budget_evicts_oldest_lines_and_preserves_fifo() {
        let tail = "z".repeat(1024 - 5);
        let per_line = 1024 + CRLF_LEN;
        let fit = MAX_PENDING_LOG_BYTES / per_line;
        assert!(fit < MAX_PENDING_LOG_LINES);
        let total = fit + 5;

        let mut q = LogQueue::new();
        for i in 0..total {
            q.push(format!("{i:05}{tail}"));
        }
        assert_eq!(q.len(), fit);
        assert_eq!(q.dropped(), 5);
        assert_eq!(q.pending_bytes(), fit * per_line);
        assert!(q.pending_bytes() <= MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES);

        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        let lines: Vec<&str> = payload.lines().collect();
        assert_eq!(lines.len(), fit);
        assert!(lines[0].starts_with("00005"));
        assert!(lines[fit - 1].starts_with(&format!("{:05}", total - 1)));
        assert_eq!(payload.len(), fit * per_line);
        assert!(notice.unwrap().contains("已丢弃 5 行"));
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
        assert_eq!(q.pending_bytes(), 0);
    }

    #[test]
    fn batch_is_bounded_for_768_lines_of_256_kib() {
        let pad = "x".repeat(256 * 1024 - 5);
        let mut q = LogQueue::new();
        for i in 0..768 {
            let owned = format!("L{i:04}{pad}");
            assert_eq!(owned.len(), 256 * 1024);
            q.push(owned);
        }
        assert_eq!(q.truncated(), 768);
        let fit = MAX_PENDING_LOG_BYTES / (MAX_LOG_LINE_BYTES + CRLF_LEN);
        assert_eq!(q.len(), fit);
        assert_eq!(q.dropped(), 768 - fit);
        assert!(q.pending_bytes() <= MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES);

        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
        assert_eq!(payload.len(), fit * (MAX_LOG_LINE_BYTES + CRLF_LEN));
        let lines: Vec<&str> = payload.lines().collect();
        assert_eq!(lines.len(), fit);
        assert!(lines.iter().all(|l| l.len() == MAX_LOG_LINE_BYTES));
        assert!(lines[0].starts_with(&format!("L{:04}", 768 - fit)));
        assert!(lines[fit - 1].starts_with("L0767"));
        let notice = notice.expect("notice expected");
        assert!(notice.contains("已截断 768 行"), "notice: {notice}");
        assert!(
            notice.contains(&format!("已丢弃 {} 行", 768 - fit)),
            "notice: {notice}"
        );
        assert_eq!(q.pending_bytes(), 0);
        assert!(q.slot_capacity() <= 64);
    }

    #[test]
    fn pop_and_clear_keep_byte_accounting_exact() {
        let mut q = LogQueue::new();
        q.push("abc");
        q.push("中");
        assert_eq!(q.pending_bytes(), 5 + 5);
        assert_eq!(q.pop().as_deref(), Some("abc"));
        assert_eq!(q.pending_bytes(), 5);
        assert_eq!(q.len(), 1);
        q.clear();
        assert_eq!(q.pending_bytes(), 0);
        assert!(q.is_empty());
    }

    #[test]
    fn clear_resets_pending_bytes_and_spare_capacity_but_keeps_counters() {
        let mut q = LogQueue::new();
        for i in 0..MAX_PENDING_LOG_LINES {
            q.push(format!("line {i}"));
        }
        let oversized = "q".repeat(MAX_LOG_LINE_BYTES + 10);
        q.push(oversized);
        assert_eq!(q.truncated(), 1);
        assert!(q.dropped() >= 1);
        assert!(q.slot_capacity() >= MAX_PENDING_LOG_LINES);

        let dropped_before = q.dropped();
        let _ = q.take_batch();
        assert_eq!(q.pending_bytes(), 0);
        assert!(q.slot_capacity() <= 64);

        for i in 0..MAX_PENDING_LOG_LINES {
            q.push(format!("again {i}"));
        }
        assert!(q.slot_capacity() >= MAX_PENDING_LOG_LINES);
        q.clear();
        assert!(q.is_empty());
        assert_eq!(q.pending_bytes(), 0);
        assert!(q.slot_capacity() <= 64);
        // Counters are cumulative and survive take_batch/clear.
        assert_eq!(q.truncated(), 1);
        assert!(q.dropped() >= dropped_before);
    }

    #[test]
    fn multiline_message_is_split_without_truncating_short_lines() {
        // One message well over the 8 KiB per-line budget, but made of short
        // lines: every line must be preserved and nothing truncated.
        let message: String = (0..500).map(|i| format!("row {i:04} value=ok\n")).collect();
        assert!(message.len() > MAX_LOG_LINE_BYTES);

        let mut q = LogQueue::new();
        q.push(&message);
        assert_eq!(q.truncated(), 0);
        assert_eq!(q.dropped(), 0);
        assert_eq!(q.len(), 500);
        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(notice.is_none(), "unexpected notice: {notice:?}");
        let lines: Vec<&str> = payload.lines().collect();
        assert_eq!(lines.len(), 500);
        assert_eq!(lines[0], "row 0000 value=ok");
        assert_eq!(lines[499], "row 0499 value=ok");
        assert_eq!(payload.len(), 500 * ("row 0000 value=ok".len() + CRLF_LEN));
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
    }

    #[test]
    fn multiline_handles_crlf_blank_lines_and_trailing_newline() {
        let mut q = LogQueue::new();
        q.push("a\r\nb\r\n");
        // CRLF stripped, trailing terminator adds no blank line.
        assert_eq!(q.len(), 2);
        assert_eq!(q.take_batch(), "a\r\nb\r\n");

        // An intentional blank line in the middle is kept.
        q.push("a\n\nb");
        assert_eq!(q.len(), 3);
        assert_eq!(q.take_batch(), "a\r\n\r\nb\r\n");

        // A lone newline is a single blank line; a bare newline tail on an
        // otherwise empty message yields nothing extra.
        q.push("\n");
        assert_eq!(q.len(), 1);
        assert_eq!(q.take_batch(), "\r\n");

        // No-trailing-newline single line and empty message keep old shape.
        q.push("");
        assert_eq!(q.len(), 1);
        assert_eq!(q.take_batch(), "\r\n");
    }

    #[test]
    fn multiline_long_lines_respect_budgets_and_report_counts() {
        // Multi-line message with 600 lines of 10 KiB each: each line is cut
        // to the 8 KiB budget, the byte budget keeps only the newest lines,
        // and a single notice reports both the truncations and evictions.
        let line = format!("{}x", "L".repeat(10 * 1024 - 1));
        let mut message = String::new();
        for i in 0..600 {
            message.push_str(&format!("{i:04}"));
            message.push_str(&line[4..]);
            message.push('\n');
        }
        let mut q = LogQueue::new();
        q.push(&message);
        let per_line = MAX_LOG_LINE_BYTES + CRLF_LEN;
        let fit = (MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES) / per_line;
        assert_eq!(q.truncated(), 600);
        assert_eq!(q.len(), fit);
        assert_eq!(q.dropped(), 600 - fit);
        assert!(q.pending_bytes() <= MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES);

        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
        let lines: Vec<&str> = payload.lines().collect();
        assert_eq!(lines.len(), fit);
        assert!(lines.iter().all(|l| l.len() == MAX_LOG_LINE_BYTES));
        assert!(lines[0].starts_with(&format!("{:04}", 600 - fit)));
        assert!(lines[fit - 1].starts_with("0599"));
        let notice = notice.expect("notice expected");
        assert!(notice.contains("已截断 600 行"), "notice: {notice}");
        assert!(
            notice.contains(&format!("已丢弃 {} 行", 600 - fit)),
            "notice: {notice}"
        );
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn notice_reports_only_new_events_and_is_not_repeated() {
        let mut q = LogQueue::new();
        // First event: one truncation, no drops.
        q.push("o".repeat(MAX_LOG_LINE_BYTES + 1));
        let batch1 = q.take_batch();
        let (_, notice1) = split_notice(&batch1);
        let notice1 = notice1.expect("truncation notice expected");
        assert!(notice1.contains("已截断 1 行"), "notice: {notice1}");
        assert!(!notice1.contains("已丢弃"), "notice: {notice1}");

        // No new events: no notice on subsequent drains.
        q.push("small");
        assert_eq!(q.take_batch(), "small\r\n");

        // Second event: one eviction over the line budget, no new truncation.
        for i in 0..MAX_PENDING_LOG_LINES + 1 {
            q.push(format!("n{i}"));
        }
        let batch2 = q.take_batch();
        let (pill, notice2) = split_notice(&batch2);
        assert_eq!(pill.lines().count(), MAX_PENDING_LOG_LINES);
        let notice2 = notice2.expect("drop notice expected");
        assert!(notice2.contains("已丢弃 1 行"), "notice: {notice2}");
        assert!(
            !notice2.contains("已截断"),
            "old truncation must not repeat: {notice2}"
        );
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn pending_notice_is_emitted_even_if_queue_was_emptied_by_pop() {
        let mut q = LogQueue::new();
        q.push("o".repeat(MAX_LOG_LINE_BYTES + 1));
        assert!(q.pop().is_some());
        assert!(q.is_empty());
        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(payload.is_empty());
        assert!(notice.unwrap().contains("已截断 1 行"));
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn clear_suppresses_stale_notice_but_reports_new_events() {
        let mut q = LogQueue::new();
        q.push("o".repeat(MAX_LOG_LINE_BYTES + 1));
        q.push("pending");
        assert_eq!(q.truncated(), 1);
        q.clear();
        // The pre-clear truncation notice must not resurface after Clear.
        assert_eq!(q.take_batch(), "");
        // Historical counters are still readable.
        assert_eq!(q.truncated(), 1);

        // New post-clear events are reported with only their own deltas.
        q.push("o".repeat(MAX_LOG_LINE_BYTES + 1));
        let batch = q.take_batch();
        let (_, notice) = split_notice(&batch);
        let notice = notice.expect("post-clear notice expected");
        assert!(notice.contains("已截断 1 行"), "notice: {notice}");
        assert_eq!(q.truncated(), 2);
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn close_flushes_enqueued_lines_then_ignores_late_pushes() {
        let mut q = LogQueue::new();
        q.push("before close 1");
        q.push("before close 2\nsecond line");
        assert_eq!(q.len(), 3);
        assert!(!q.is_closed());
        q.close();
        assert!(q.is_closed());
        // Late worker logs after close are ignored; enqueued lines stay put.
        q.push("late 1");
        q.push("late\nmulti");
        assert_eq!(q.len(), 3);

        // UI thread drains everything that was enqueued before close.
        let batch = q.take_batch();
        assert_eq!(batch, "before close 1\r\nbefore close 2\r\nsecond line\r\n");
        assert_eq!(q.take_batch(), "");
        assert_eq!(q.pending_bytes(), 0);

        // Closing again is idempotent and pushes remain ignored.
        q.close();
        q.push("still late");
        assert_eq!(q.take_batch(), "");
        assert_eq!(q.dropped(), 0);
        assert_eq!(q.truncated(), 0);
    }

    #[test]
    fn close_drain_still_emits_pending_truncation_and_drop_notice() {
        let mut q = LogQueue::new();
        q.push("o".repeat(MAX_LOG_LINE_BYTES + 1));
        for i in 0..MAX_PENDING_LOG_LINES + 1 {
            q.push(format!("n{i}"));
        }
        let dropped_before = q.dropped();
        assert_eq!(q.truncated(), 1);
        assert!(dropped_before >= 1);

        let expected_lines = q.len();
        q.close();
        q.push("late".repeat(MAX_LOG_LINE_BYTES)); // ignored: must not add counters
        assert_eq!(q.dropped(), dropped_before);
        assert_eq!(q.truncated(), 1);
        assert_eq!(q.len(), expected_lines);

        let batch = q.take_batch();
        let (payload, notice) = split_notice(&batch);
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
        assert_eq!(payload.lines().count(), expected_lines);
        let notice = notice.expect("pre-close notice expected");
        assert!(notice.contains("已截断 1 行"), "notice: {notice}");
        assert!(
            notice.contains(&format!("已丢弃 {dropped_before} 行")),
            "notice: {notice}"
        );
        assert_eq!(q.take_batch(), "");
    }

    #[test]
    fn clear_boundary_drops_enqueued_lines_and_keeps_later_messages() {
        let mut q = LogQueue::new();
        q.push("old one");
        q.push("old two\nold three");
        q.clear();
        // Messages arriving after clear are accepted and shown normally.
        q.push("new after clear");
        let batch = q.take_batch();
        assert_eq!(batch, "new after clear\r\n");
        assert_eq!(q.take_batch(), "");
        assert_eq!(q.pending_bytes(), 0);
    }

    #[test]
    fn clear_does_not_reopen_a_closed_queue() {
        let mut q = LogQueue::new();
        q.push("enqueued");
        q.close();
        q.clear();
        assert!(q.is_closed());
        assert!(q.is_empty());
        q.push("late after clear");
        assert!(q.is_empty());
        assert_eq!(q.take_batch(), "");
        assert_eq!(q.pending_bytes(), 0);
    }

    #[test]
    fn close_keeps_budget_and_counter_state_unchanged_for_ignored_pushes() {
        let tail = "z".repeat(1024 - 5);
        let mut q = LogQueue::new();
        for i in 0..100 {
            q.push(format!("{i:05}{tail}"));
        }
        let (len, bytes, dropped, truncated) =
            (q.len(), q.pending_bytes(), q.dropped(), q.truncated());
        q.close();
        for _ in 0..1000 {
            q.push("x".repeat(256 * 1024));
            q.push("multi\nline\nlate");
        }
        assert_eq!(q.len(), len);
        assert_eq!(q.pending_bytes(), bytes);
        assert_eq!(q.dropped(), dropped);
        assert_eq!(q.truncated(), truncated);
        assert!(q.pending_bytes() <= MAX_PENDING_LOG_BYTES - NOTICE_RESERVE_BYTES);

        let batch = q.take_batch();
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
        assert_eq!(q.pending_bytes(), 0);
    }

    #[test]
    fn worst_case_notice_fits_reserved_budget() {
        let notice = format_notice(usize::MAX, usize::MAX);
        assert!(notice.len() <= NOTICE_RESERVE_BYTES, "len={}", notice.len());
        assert!(notice.starts_with(NOTICE_PREFIX));
        assert!(notice.ends_with("\r\n"));
        assert_eq!(format_notice(0, 0), "");

        // A queue filled right up to the payload cap still fits payload plus
        // the worst-case notice inside the original total byte budget.
        let mut q = LogQueue::new();
        let line = "p".repeat(MAX_LOG_LINE_BYTES);
        for _ in 0..MAX_PENDING_LOG_LINES {
            q.push(&line);
        }
        let batch = q.take_batch();
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
    }
}
