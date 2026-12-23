use super::{MailFilter, Verdict};
use crate::config::ExecFilterConfig;
use std::{
    io::{Read, Write},
    process::{Command, Stdio},
    thread,
};

/// Pipes the mail into an executable: exit code 0 accepts the mail
/// (stdout, if non-empty, replaces the mail), 1 drops it, anything else is an error.
pub struct ExecFilter {
    name: String,
    config: ExecFilterConfig,
}
impl ExecFilter {
    pub fn new(name: String, config: &ExecFilterConfig) -> Self {
        Self {
            name,
            config: config.clone(),
        }
    }
}

impl MailFilter for ExecFilter {
    fn check(&self, srcname: &str, data: Vec<u8>) -> Result<Verdict, String> {
        let mut cmd = Command::new(&self.config.executable);
        cmd.stdin(Stdio::piped()).stdout(Stdio::piped());
        if let Some(args) = &self.config.arguments {
            cmd.args(args);
        }
        if let Some(env) = &self.config.environment {
            cmd.envs(env);
        }
        cmd.env("IMAPFETCH_FILTER", &self.name)
            .env("IMAPFETCH_SOURCE", srcname);
        let mut child = cmd
            .spawn()
            .map_err(|e| format!("Failed to spawn filter {}: {}", self.name, e))?;

        // write from a thread, so a filter producing output before reading all input cannot deadlock
        let mut stdin = child.stdin.take().unwrap();
        let original = data.clone();
        let writer = thread::spawn(move || stdin.write_all(&data));
        let mut output = Vec::new();
        child
            .stdout
            .take()
            .unwrap()
            .read_to_end(&mut output)
            .map_err(|e| format!("Failed to read filter output: {}", e))?;
        let status = child
            .wait()
            .map_err(|e| format!("Failed to wait for filter {}: {}", self.name, e))?;
        let _ = writer.join();

        match status.code() {
            Some(0) if output.is_empty() => Ok(Verdict::Accept(original)),
            Some(0) => Ok(Verdict::Accept(output)),
            Some(1) => Ok(Verdict::Drop(format!(
                "exec filter {} rejected the mail",
                self.name
            ))),
            other => Err(format!(
                "Filter {} failed with exit status {:?}",
                self.name, other
            )),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(script: &str) -> Result<Verdict, String> {
        ExecFilter::new(
            "t".into(),
            &ExecFilterConfig {
                executable: "/bin/sh".into(),
                arguments: Some(vec!["-c".into(), script.into()]),
                environment: None,
                drop_to: vec![],
                drop_also_deliver: false,
                max_attempts: None,
            },
        )
        .check("src", b"mail".to_vec())
    }

    #[test]
    fn exit_codes_map_to_verdicts() {
        assert!(matches!(run("cat >/dev/null"), Ok(Verdict::Accept(d)) if d == b"mail"));
        assert!(matches!(run("cat; echo X"), Ok(Verdict::Accept(d)) if d == b"mailX\n"));
        assert!(matches!(run("exit 1"), Ok(Verdict::Drop(_))));
        assert!(run("exit 2").is_err());
    }
}
