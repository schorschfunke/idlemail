use std::time::Duration;

use crate::hub::{HubSourceChannel, MailAgent};

mod common;
pub mod imap_idle;
pub mod imap_poll;
pub mod testsrc;

pub trait MailSource: MailAgent {
    fn start(&mut self, channel: HubSourceChannel);
    /// True if the worker thread has terminated (e.g. after a panic)
    fn is_finished(&self) -> bool {
        false
    }
    /// Maximum time without heartbeat before the source is considered stuck
    fn heartbeat_timeout(&self) -> Option<Duration> {
        None
    }
    /// Detaches the current worker so the source can be started again
    fn abandon(&mut self) {}
}
