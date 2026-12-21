use crate::hub::{HubRetryAgentChannel, MailAgent};

pub mod sqlite;

pub trait MailRetryAgent: MailAgent {
    fn start(&mut self, channel: HubRetryAgentChannel);
}
