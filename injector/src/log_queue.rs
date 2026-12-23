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

const CRLF_LEN: usize = 2;

// A truncated line must always fit in an empty queue.
const _: () = assert!(MAX_LOG_LINE_BYTES + CRLF_LEN <= MAX_PENDING_LOG_BYTES);

#[derive(Debug, Default)]
pub struct LogQueue {
    lines: VecDeque<String>,
    bytes: usize,
    dropped: usize,
    truncated: usize,
}

impl LogQueue {
    pub const fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            bytes: 0,
            dropped: 0,
            truncated: 0,
        }
    }

    /// Append one log line. Lines longer than [`MAX_LOG_LINE_BYTES`] are cut
    /// on a UTF-8 character boundary and counted in [`Self::truncated`].
    /// Oldest lines are evicted to respect the line and byte budgets; each
    /// eviction is counted in [`Self::dropped`].
    pub fn push(&mut self, line: impl AsRef<str>) {
        let src = line.as_ref();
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
                || self.bytes + cost > MAX_PENDING_LOG_BYTES)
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
    /// appending CRLF to each line. Empty when nothing is queued. The output
    /// is bounded by [`MAX_PENDING_LOG_BYTES`] because the queue is.
    pub fn take_batch(&mut self) -> String {
        if self.lines.is_empty() {
            return String::new();
        }
        let mut batch = String::with_capacity(self.bytes);
        while let Some(line) = self.lines.pop_front() {
            batch.push_str(&line);
            batch.push_str("\r\n");
        }
        self.bytes = 0;
        // Do not keep a large ring-buffer allocation around after draining.
        self.lines.shrink_to_fit();
        batch
    }

    pub fn clear(&mut self) {
        self.lines.clear();
        self.bytes = 0;
        self.lines.shrink_to_fit();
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
        assert!(batch.starts_with("line 2\r\n"));
        assert!(batch.ends_with(&format!("line {}\r\n", MAX_PENDING_LOG_LINES + 1)));
        assert_eq!(batch.lines().count(), MAX_PENDING_LOG_LINES);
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
        let lens: Vec<usize> = batch.lines().map(str::len).collect();
        assert_eq!(lens, vec![MAX_LOG_LINE_BYTES, MAX_LOG_LINE_BYTES]);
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
        let kept = batch.strip_suffix("\r\n").unwrap();
        assert_eq!(kept.len(), MAX_LOG_LINE_BYTES - 2);
        assert_eq!(kept, "a".repeat(MAX_LOG_LINE_BYTES - 2));

        // A 4-byte emoji straddling the boundary is also backed off.
        let mut line2 = "b".repeat(MAX_LOG_LINE_BYTES - 1);
        line2.push('🚀');
        let mut q2 = LogQueue::new();
        q2.push(line2);
        let batch2 = q2.take_batch();
        assert_eq!(
            batch2.strip_suffix("\r\n").unwrap().len(),
            MAX_LOG_LINE_BYTES - 1
        );

        // A multi-byte char that ends exactly on the budget is kept whole.
        let mut line3 = "c".repeat(MAX_LOG_LINE_BYTES - 3);
        line3.push('中');
        let mut q3 = LogQueue::new();
        q3.push(line3);
        let batch3 = q3.take_batch();
        let kept3 = batch3.strip_suffix("\r\n").unwrap();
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
        assert!(q.pending_bytes() <= MAX_PENDING_LOG_BYTES);

        let batch = q.take_batch();
        let lines: Vec<&str> = batch.lines().collect();
        assert_eq!(lines.len(), fit);
        assert!(lines[0].starts_with("00005"));
        assert!(lines[fit - 1].starts_with(&format!("{:05}", total - 1)));
        assert_eq!(batch.len(), fit * per_line);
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
        assert!(q.pending_bytes() <= MAX_PENDING_LOG_BYTES);

        let batch = q.take_batch();
        assert!(batch.len() <= MAX_PENDING_LOG_BYTES);
        assert_eq!(batch.len(), fit * (MAX_LOG_LINE_BYTES + CRLF_LEN));
        let lines: Vec<&str> = batch.lines().collect();
        assert_eq!(lines.len(), fit);
        assert!(lines.iter().all(|l| l.len() == MAX_LOG_LINE_BYTES));
        assert!(lines[0].starts_with(&format!("L{:04}", 768 - fit)));
        assert!(lines[fit - 1].starts_with("L0767"));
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
}
