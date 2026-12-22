use crate::{
    config::FilterConfig,
    filters::{exec::ExecFilter, rspamd::RspamdFilter},
};

pub mod exec;
pub mod rspamd;

pub enum Verdict {
    /// Deliver the mail, possibly modified by the filter
    Accept(Vec<u8>),
    /// Mail is greylisted (tagged); delivered normally unless `greylist_to` is configured
    Greylist(Vec<u8>),
    /// Silently discard the mail
    Drop(String),
}

pub trait MailFilter: Send {
    /// An `Err` means the filter could not decide; the mail must not be lost.
    fn check(&self, srcname: &str, data: Vec<u8>) -> Result<Verdict, String>;
}

pub fn from_config(name: &str, config: &FilterConfig) -> Box<dyn MailFilter> {
    match config {
        FilterConfig::Rspamd(c) => Box::new(RspamdFilter::new(name.to_owned(), c)),
        FilterConfig::Exec(c) => Box::new(ExecFilter::new(name.to_owned(), c)),
    }
}
