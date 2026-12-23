//! Bounded FIFO queue that carries log lines from worker threads to the UI
//! thread. Kept free of Win32 imports so it can be unit-tested in isolation.

use std::collections::VecDeque;

/// Maximum number of queued log lines kept while the UI thread is busy.
pub const MAX_PENDING_LOG_LINES: usize = 512;

#[derive(Debug, Default)]
pub struct LogQueue {
    lines: VecDeque<String>,
    dropped: usize,
}

impl LogQueue {
    pub const fn new() -> Self {
        Self {
            lines: VecDeque::new(),
            dropped: 0,
        }
    }

    /// Append one log line, discarding the oldest queued line when full.
    pub fn push(&mut self, line: impl Into<String>) {
        if self.lines.len() >= MAX_PENDING_LOG_LINES {
            self.lines.pop_front();
            self.dropped += 1;
        }
        self.lines.push_back(line.into());
    }

    pub fn pop(&mut self) -> Option<String> {
        self.lines.pop_front()
    }

    /// Remove every pending line and format them for the edit control,
    /// appending CRLF to each line. Empty when nothing is queued.
    pub fn take_batch(&mut self) -> String {
        let mut batch = String::new();
        while let Some(line) = self.lines.pop_front() {
            batch.push_str(&line);
            batch.push_str("\r\n");
        }
        batch
    }

    pub fn clear(&mut self) {
        self.lines.clear();
    }

    pub fn len(&self) -> usize {
        self.lines.len()
    }

    pub fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Number of oldest lines discarded because the queue was full.
    pub fn dropped(&self) -> usize {
        self.dropped
    }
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
}
