//! Drain the pipe even after the diagnostic buffer fills. SSH can write
//! enough warnings to block a long-running tunnel if nobody reads them.
use std::time::Duration;
use tokio::{io::AsyncReadExt, process::ChildStderr, task::JoinHandle};

pub(crate) struct Diagnostic(JoinHandle<String>);

impl Drop for Diagnostic {
    fn drop(&mut self) {
        self.0.abort();
    }
}

impl Diagnostic {
    pub(super) fn capture(mut pipe: ChildStderr) -> Self {
        Self(tokio::spawn(async move {
            let mut bytes = Vec::new();
            let mut buf = [0; 2048];
            while let Ok(n) = pipe.read(&mut buf).await {
                if n == 0 {
                    break;
                }
                bytes.extend_from_slice(&buf[..n]);
                bytes.drain(..bytes.len().saturating_sub(8192));
            }
            reason(&bytes)
        }))
    }

    pub(super) async fn finish(mut self) -> Option<String> {
        // A grandchild might still have stderr open.
        tokio::time::timeout(Duration::from_millis(250), &mut self.0)
            .await
            .ok()?
            .ok()
            .filter(|s| !s.is_empty())
    }
}

fn reason(bytes: &[u8]) -> String {
    let text = String::from_utf8_lossy(bytes);
    let clean: String = text
        .chars()
        .filter(|&ch| {
            ch == '\n'
                || !(ch.is_control()
                    || matches!(ch, '\u{061c}' | '\u{200e}' | '\u{200f}' | '\u{2028}'..='\u{202e}'|'\u{2066}'..='\u{2069}'))
        })
        .collect();
    // The useful warning often comes before a generic verification failure.
    let line = clean
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .max_by_key(|line| {
            if line.contains("REMOTE HOST IDENTIFICATION HAS CHANGED") {
                3
            } else if line.contains("Permission denied")
                || line.contains("Could not resolve hostname")
                || line.contains("host key is known")
            {
                2
            } else {
                1
            }
        });
    line.unwrap_or_default()
        .trim_matches('@')
        .trim()
        .chars()
        .take(1024)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn selects_useful_ssh_errors() {
        let banner=b"@@ WARNING: REMOTE HOST IDENTIFICATION HAS CHANGED! @@\r\nHost key verification failed.\r\n";
        assert!(reason(banner).contains("HAS CHANGED"));
        assert_eq!(
            reason(b"\x1bPermission denied\x07\r\n"),
            "Permission denied"
        );
        assert_eq!(reason(&[b'A'; 10000]).len(), 1024);
    }
}
