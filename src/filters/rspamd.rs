use super::{MailFilter, Verdict};
use crate::config::RspamdFilterConfig;
use std::{
    io::{Read, Write},
    net::{TcpStream, ToSocketAddrs},
    time::Duration,
};

pub struct RspamdFilter {
    name: String,
    config: RspamdFilterConfig,
}
impl RspamdFilter {
    pub fn new(name: String, config: &RspamdFilterConfig) -> Self {
        Self {
            name,
            config: config.clone(),
        }
    }

    fn request(&self, srcname: &str, data: &[u8]) -> Result<serde_json::Value, String> {
        let timeout = Duration::from_secs(self.config.timeout);
        let addr = (self.config.server.as_str(), self.config.port)
            .to_socket_addrs()
            .map_err(|e| format!("Failed to resolve rspamd server: {}", e))?
            .next()
            .ok_or("rspamd server resolved to no address")?;
        let mut stream = TcpStream::connect_timeout(&addr, timeout)
            .map_err(|e| format!("Failed to connect to rspamd: {}", e))?;
        stream.set_read_timeout(Some(timeout)).ok();
        stream.set_write_timeout(Some(timeout)).ok();

        // HTTP/1.0 avoids chunked responses; the body is read until EOF
        let mut head = format!(
            "POST /checkv2 HTTP/1.0\r\nHost: {}\r\nContent-Length: {}\r\nFrom-Source: {}\r\n",
            self.config.server,
            data.len(),
            srcname.replace(['\r', '\n'], " ")
        );
        if let Some(password) = &self.config.password {
            head.push_str(&format!(
                "Password: {}\r\n",
                password.replace(['\r', '\n'], "")
            ));
        }
        head.push_str("\r\n");
        stream
            .write_all(head.as_bytes())
            .and_then(|_| stream.write_all(data))
            .map_err(|e| format!("Failed to send mail to rspamd: {}", e))?;

        let mut response = Vec::new();
        stream
            .read_to_end(&mut response)
            .map_err(|e| format!("Failed to read rspamd response: {}", e))?;
        parse_response(&response)
    }
}

fn parse_response(response: &[u8]) -> Result<serde_json::Value, String> {
    let split = response
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .ok_or("Malformed rspamd response")?;
    let status_line = String::from_utf8_lossy(&response[..split])
        .lines()
        .next()
        .unwrap_or_default()
        .to_owned();
    if status_line.split_whitespace().nth(1) != Some("200") {
        return Err(format!("rspamd returned: {}", status_line));
    }
    serde_json::from_slice(&response[split + 4..])
        .map_err(|e| format!("Invalid rspamd JSON response: {}", e))
}

fn tag(data: Vec<u8>, spam: bool, score: f64, action: &str) -> Vec<u8> {
    let mut tagged = format!(
        "X-Spam-Flag: {}\r\nX-Spam-Score: {:.2}\r\nX-Spam-Action: {}\r\n",
        if spam { "YES" } else { "NO" },
        score,
        action.replace(['\r', '\n'], " ")
    )
    .into_bytes();
    tagged.extend(data);
    tagged
}

impl MailFilter for RspamdFilter {
    fn check(&self, srcname: &str, data: Vec<u8>) -> Result<Verdict, String> {
        let result = self.request(srcname, &data)?;
        let action = result["action"].as_str().unwrap_or("no action");
        let score = result["score"].as_f64().unwrap_or(0.0);
        if self.config.drop_actions.iter().any(|a| a == action) {
            return Ok(Verdict::Drop(format!(
                "rspamd filter {}: action '{}', score {:.2}",
                self.name, action, score
            )));
        }
        let spam = !matches!(action, "no action" | "greylist");
        let tagged = tag(data, spam, score, action);
        if action == "greylist" {
            return Ok(Verdict::Greylist(tagged));
        }
        Ok(Verdict::Accept(tagged))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{net::TcpListener, thread};

    fn serve(response: &'static str) -> u16 {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        thread::spawn(move || {
            let (mut s, _) = listener.accept().unwrap();
            let mut buf = [0u8; 4096];
            // drain the request (headers and body are sent separately) so closing doesn't reset the connection
            s.set_read_timeout(Some(Duration::from_millis(200)))
                .unwrap();
            while matches!(s.read(&mut buf), Ok(n) if n > 0) {}
            s.write_all(response.as_bytes()).unwrap();
        });
        port
    }

    fn filter(port: u16) -> RspamdFilter {
        RspamdFilter::new(
            "t".into(),
            &RspamdFilterConfig {
                server: "127.0.0.1".into(),
                port,
                password_ref: None,
                password: None,
                timeout: 5,
                drop_actions: vec!["reject".into()],
                drop_to: vec![],
                greylist_to: vec![],
                drop_also_deliver: false,
                greylist_also_deliver: false,
                max_attempts: None,
            },
        )
    }

    #[test]
    fn tags_spam_and_drops_rejects() {
        let port = serve("HTTP/1.0 200 OK\r\n\r\n{\"action\":\"add header\",\"score\":7.5}");
        match filter(port).check("s", b"Subject: x\r\n\r\nbody".to_vec()) {
            Ok(Verdict::Accept(d)) => {
                let d = String::from_utf8(d).unwrap();
                assert!(d.starts_with("X-Spam-Flag: YES\r\nX-Spam-Score: 7.50"));
                assert!(d.ends_with("Subject: x\r\n\r\nbody"));
            }
            _ => panic!("expected accept"),
        }
        let port = serve("HTTP/1.0 200 OK\r\n\r\n{\"action\":\"reject\",\"score\":20}");
        assert!(matches!(
            filter(port).check("s", b"x".to_vec()),
            Ok(Verdict::Drop(_))
        ));
    }

    #[test]
    fn greylist_action_yields_greylist_verdict() {
        let port = serve("HTTP/1.0 200 OK\r\n\r\n{\"action\":\"greylist\",\"score\":4}");
        assert!(matches!(
            filter(port).check("s", b"x".to_vec()),
            Ok(Verdict::Greylist(_))
        ));
    }

    #[test]
    fn server_errors_are_not_verdicts() {
        let port = serve("HTTP/1.0 500 Oops\r\n\r\n{}");
        assert!(filter(port).check("s", b"x".to_vec()).is_err());
    }
}
