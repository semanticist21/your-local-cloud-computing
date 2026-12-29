use anyhow::{Context, Result, bail, ensure};
use std::{
    collections::BTreeMap,
    fs,
    net::{Ipv4Addr, Ipv6Addr},
    num::NonZeroU32,
    path::{Path, PathBuf},
    sync::Arc,
    time::Duration,
};
use tokio::{
    io::{AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    sync::Mutex,
    task::JoinSet,
    time::{Instant, sleep_until, timeout},
};

const BLOCK: usize = 32 * 1024;

pub(super) struct DownloadLimit {
    rate: Arc<Rate>,
    curl_home: PathBuf,
    listener: tokio::task::JoinHandle<()>,
}

impl Drop for DownloadLimit {
    fn drop(&mut self) {
        self.listener.abort();
    }
}

struct Rate {
    bytes_per_second: f64,
    next: Mutex<Instant>,
}

impl Rate {
    async fn write(&self, out: &mut (impl AsyncWrite + Unpin), bytes: &[u8]) -> Result<()> {
        for block in bytes.chunks(BLOCK) {
            // Queue one block per stream. Allow timer jitter, never bank idle bandwidth.
            let mut next = self.next.lock().await;
            let now = Instant::now();
            if now.duration_since(*next) > Duration::from_millis(20) {
                *next = now;
            }
            *next += Duration::from_secs_f64(block.len() as f64 / self.bytes_per_second);
            sleep_until(*next).await;
            drop(next);
            out.write_all(block).await?;
        }
        Ok(())
    }
}

impl DownloadLimit {
    pub(super) async fn start(data: &Path, option: Option<NonZeroU32>) -> Result<Option<Self>> {
        let mb = match option {
            Some(mb) => mb,
            None => match fs::read_to_string(data.join("download-mb-per-sec")) {
                Ok(value) => value
                    .strip_prefix('\u{feff}')
                    .unwrap_or(&value)
                    .trim()
                    .parse()
                    .context("download-mb-per-sec must be a positive integer")?,
                Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
                Err(e) => return Err(e).context("read download-mb-per-sec"),
            },
        };
        let rate = Arc::new(Rate {
            bytes_per_second: f64::from(mb.get()) * 1_000_000.0,
            next: Mutex::new(Instant::now()),
        });
        let socket = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let password = uuid::Uuid::new_v4().simple().to_string();
        let curl_home = data.join("curl-home");
        super::private_dir(&curl_home)?;
        let mut config = tempfile::NamedTempFile::new_in(&curl_home)?;
        use std::io::Write;
        writeln!(
            config,
            "proxy = \"socks5h://ylcc:{password}@{}\"",
            socket.local_addr()?
        )?;
        config.persist(curl_home.join(".curlrc"))?;
        eprintln!("worker download limit: {mb} MB/s shared by Hub inputs and native curl");
        let shared = rate.clone();
        let listener = tokio::spawn(async move {
            let mut streams = JoinSet::new();
            loop {
                tokio::select! {
                    Some(_) = streams.join_next(), if !streams.is_empty() => (),
                    accepted = socket.accept(), if streams.len() < 128 => {
                        let (client, _) = match accepted {
                            Ok(pair) => pair,
                            Err(e) => {
                                eprintln!("curl proxy accept: {e}");
                                tokio::time::sleep(Duration::from_secs(1)).await;
                                continue;
                            }
                        };
                        let rate = shared.clone();
                        let password = password.clone();
                        streams.spawn(async move { relay(client, &password, rate).await });
                    }
                }
            }
        });
        Ok(Some(Self {
            rate,
            curl_home,
            listener,
        }))
    }

    pub(super) async fn write(
        &self,
        out: &mut (impl AsyncWrite + Unpin),
        bytes: &[u8],
    ) -> Result<()> {
        self.rate.write(out, bytes).await
    }

    pub(super) fn configure_curl(&self, env: &mut BTreeMap<String, String>) {
        let value = |key: &str| {
            let configured = if cfg!(windows) {
                env.iter()
                    .find(|(name, _)| name.eq_ignore_ascii_case(key))
                    .map(|(_, value)| value)
            } else {
                env.get(key)
            };
            configured
                .cloned()
                .or_else(|| std::env::var(key).ok())
                .filter(|v| !v.is_empty())
        };
        let proxy = [
            "CURL_HOME",
            "http_proxy",
            "https_proxy",
            "all_proxy",
            "HTTP_PROXY",
            "HTTPS_PROXY",
            "ALL_PROXY",
        ]
        .iter()
        .any(|key| value(key).is_some());
        let config = ["HOME", "USERPROFILE", "APPDATA", "XDG_CONFIG_HOME"]
            .iter()
            .filter_map(|key| value(key))
            .map(PathBuf::from)
            .any(|home| {
                [
                    ".curlrc",
                    "_curlrc",
                    "curlrc",
                    "Application Data/.curlrc",
                    "Application Data/_curlrc",
                ]
                .iter()
                .any(|file| home.join(file).exists())
            });
        if proxy || config {
            eprintln!(
                "worker download limit: leaving native curl unthrottled to preserve existing proxy or curl settings"
            );
        } else {
            env.insert(
                "CURL_HOME".into(),
                self.curl_home.to_string_lossy().into_owned(),
            );
        }
    }
}

// Only authenticated SOCKS5 CONNECT. curl retains end-to-end TLS and handles redirects.
async fn connect(client: &mut TcpStream, password: &str) -> Result<TcpStream> {
    ensure!(client.read_u8().await? == 5, "expected SOCKS5");
    let mut field = [0u8; 255];
    let len = client.read_u8().await? as usize;
    client.read_exact(&mut field[..len]).await?;
    ensure!(field[..len].contains(&2), "authentication required");
    client.write_all(&[5, 2]).await?;
    ensure!(
        client.read_u8().await? == 1,
        "invalid authentication version"
    );
    for expected in ["ylcc", password] {
        let len = client.read_u8().await? as usize;
        client.read_exact(&mut field[..len]).await?;
        ensure!(
            &field[..len] == expected.as_bytes(),
            "invalid proxy credentials"
        );
    }
    client.write_all(&[1, 0]).await?;
    client.read_exact(&mut field[..3]).await?;
    ensure!(field[..3] == [5, 1, 0], "expected CONNECT");
    let host = match client.read_u8().await? {
        1 => Ipv4Addr::from(client.read_u32().await?).to_string(),
        4 => Ipv6Addr::from(client.read_u128().await?).to_string(),
        3 => {
            let len = client.read_u8().await? as usize;
            client.read_exact(&mut field[..len]).await?;
            std::str::from_utf8(&field[..len])?.to_owned()
        }
        _ => bail!("invalid address"),
    };
    let port = client.read_u16().await?;
    let remote = TcpStream::connect((host.as_str(), port)).await?;
    client.write_all(&[5, 0, 0, 1, 0, 0, 0, 0, 0, 0]).await?;
    Ok(remote)
}

async fn relay(mut client: TcpStream, password: &str, rate: Arc<Rate>) -> Result<()> {
    let mut remote = timeout(Duration::from_secs(30), connect(&mut client, password)).await??;
    let (mut from_client, mut to_client) = client.split();
    let (mut from_remote, mut to_remote) = remote.split();
    let download = async {
        let mut buffer = vec![0; BLOCK];
        loop {
            let count = from_remote.read(&mut buffer).await?;
            if count == 0 {
                return Ok(());
            }
            rate.write(&mut to_client, &buffer[..count]).await?;
        }
    };
    // curl closes the local connection on cancellation even if the server never replies.
    tokio::select! {
        result = download => result,
        result = tokio::io::copy(&mut from_client, &mut to_remote) => { result?; Ok(()) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn curl_timeout_releases_a_relay_with_a_silent_server() {
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let mut curl = tokio::process::Command::new("curl")
            .args([
                "-q",
                "--noproxy",
                "",
                "--proxy",
                &format!("socks5h://ylcc:test@{}", proxy.local_addr().unwrap()),
                "--max-time",
                "1",
                "-s",
                &format!("http://{}", server.local_addr().unwrap()),
            ])
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let rate = Arc::new(Rate {
            bytes_per_second: 1_000_000.0,
            next: Mutex::new(Instant::now()),
        });
        timeout(Duration::from_secs(5), async {
            let (client, _) = proxy.accept().await.unwrap();
            let (done, connected) = tokio::join!(relay(client, "test", rate), server.accept());
            let _silent = connected.unwrap();
            assert_eq!(curl.wait().await.unwrap().code(), Some(28));
            // A reset is also a valid way for the local curl process to disconnect.
            drop(done);
        })
        .await
        .expect("relay outlived curl");
    }
}
