#![cfg(test)]
use crate::kumod::target_bin;
use anyhow::Context;
use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::process::Stdio;
use std::time::Duration;
use tempfile::TempDir;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};

#[derive(Debug)]
pub struct ProxyDaemon {
    #[allow(unused)]
    pub dir: TempDir,
    pub listeners: BTreeMap<String, SocketAddr>,
    child: Child,
}

#[derive(Default, Debug)]
pub struct ProxyArgs {
    /// Path to the Lua proxy config file.
    /// If None, uses legacy CLI mode with --listen 127.0.0.1:0
    pub proxy_config: Option<String>,
    pub env: Vec<(String, String)>,
}

impl ProxyDaemon {
    pub async fn spawn(args: ProxyArgs) -> anyhow::Result<Self> {
        let path = target_bin("proxy-server")?;

        let dir = tempfile::tempdir().context("make temp dir")?;

        let mut cmd = Command::new(&path);

        // Use either --proxy-config or legacy --listen mode
        let label = match &args.proxy_config {
            Some(config_file) => {
                cmd.args(["--proxy-config", config_file]);
                config_file.clone()
            }
            None => {
                cmd.args(["--listen", "127.0.0.1:0"]);
                "legacy-mode".to_string()
            }
        };

        cmd.env(
            "KUMO_PROXY_LOG",
            "proxy_server=trace,kumo_server_common=info,kumo_server_runtime=info",
        )
        .env("KUMO_PROXY_TEST_DIR", dir.path())
        .envs(args.env.iter().cloned())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .stdin(Stdio::null())
        .kill_on_drop(true);

        let cmd_label = format!("{cmd:?}");

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawning {cmd_label}"))?;

        let mut stderr = BufReader::new(child.stderr.take().unwrap());

        // Send stdout to stderr
        let mut stdout = child.stdout.take().unwrap();

        async fn copy_stream_with_line_prefix<SRC, DEST>(
            prefix: &str,
            src: SRC,
            mut dest: DEST,
        ) -> std::io::Result<()>
        where
            SRC: AsyncRead + Unpin,
            DEST: AsyncWrite + Unpin,
        {
            let mut src = tokio::io::BufReader::new(src);
            loop {
                let mut line = String::new();
                src.read_line(&mut line).await?;
                if !line.is_empty() {
                    dest.write_all(format!("{prefix}: {line}").as_bytes())
                        .await?;
                }
            }
        }

        let stdout_prefix = format!("{label} stdout");
        tokio::spawn(async move {
            copy_stream_with_line_prefix(&stdout_prefix, &mut stdout, &mut tokio::io::stderr())
                .await
        });

        // Wait until the server initializes, collect the information
        // about the various listeners that it starts
        let mut listeners = BTreeMap::new();
        loop {
            let mut line = String::new();
            stderr.read_line(&mut line).await?;
            if line.is_empty() {
                anyhow::bail!("Unexpected EOF while reading output from {cmd_label}");
            }
            eprintln!("{}", line.trim());

            if line.contains("initialization complete") {
                break;
            }

            if let Some((_, addr)) = line.trim().rsplit_once("http listener on ") {
                listeners.insert("http".to_string(), addr.parse()?);
            }

            // Match "proxy listener on ..." or "proxy listener (TLS) on ..."
            if line.contains("proxy listener") && line.contains(" on ") {
                let is_tls = line.contains("(TLS)");
                // Extract the address from the end of the line
                let addr_str = line
                    .trim()
                    .rsplit(' ')
                    .next()
                    .unwrap_or("")
                    .trim_matches('"');
                if let Ok(addr) = addr_str.parse::<SocketAddr>() {
                    let proto = if is_tls { "proxy_tls" } else { "proxy" };
                    listeners.insert(proto.to_string(), addr);
                }
            }
        }

        // Now just pipe the output through to the test harness
        let stderr_prefix = format!("{label} stderr");
        tokio::spawn(async move {
            copy_stream_with_line_prefix(&stderr_prefix, &mut stderr, &mut tokio::io::stderr())
                .await
        });

        Ok(Self {
            child,
            listeners,
            dir,
        })
    }

    pub async fn stop(&mut self) -> anyhow::Result<()> {
        let id = self.child.id().ok_or_else(|| anyhow::anyhow!("no pid!?"))?;
        let pid = nix::unistd::Pid::from_raw(id as _);
        nix::sys::signal::kill(pid, nix::sys::signal::SIGINT)?;
        tokio::select! {
            _ = self.child.wait() => Ok(()),
            _ = tokio::time::sleep(Duration::from_secs(30)) => {
                eprintln!("proxy daemon didn't stop within 30 seconds");
                self.child.start_kill()?;
                Ok(())
            }
        }
    }

    pub fn listener(&self, service: &str) -> SocketAddr {
        match self.listeners.get(service) {
            Some(addr) => *addr,
            None => panic!(
                "listener service {service} is not defined. Available: {:?}",
                self.listeners.keys().collect::<Vec<_>>()
            ),
        }
    }
}
