//! A loopback stand-in for the USR-DR134's web interface, starting from the bench gateway's
//! pages. Like the hardware, it stores a save as it arrives, clearing every field the save
//! omits, and answers a restart request by dropping the connection and then dropping every
//! connection while it restarts.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex, MutexGuard,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use plestev_devices::gateway::dr134::{Page, Parameters, RESTART_PATH, STATUS_PATH, Status};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    task::JoinHandle,
    time::{self, Instant},
};
use tracing::{debug, warn};

/// About how long the bench gateway stops answering after a restart request.
pub const BENCH_RESTART: Duration = Duration::from_millis(3500);
/// `Basic` credentials for the bench gateway's factory login, admin and admin.
pub const BENCH_AUTHORIZATION: &str = "Basic YWRtaW46YWRtaW4=";

const MAX_REQUEST: usize = 4096;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);

struct State {
    parameters: Mutex<Parameters>,
    status: Status,
    restart: Duration,
    restarting_until: Mutex<Option<Instant>>,
    ignore_saves: AtomicBool,
    ignore_restarts: AtomicBool,
}

pub struct WebSimulator {
    address: SocketAddr,
    state: Arc<State>,
    task: JoinHandle<()>,
}

/// What the simulator does with one request.
enum Reply {
    Page(String),
    Unauthorized,
    NotFound,
    /// Closes the connection without a reply.
    Silence,
}

impl WebSimulator {
    /// `restart` is how long the gateway drops connections after a restart request.
    pub async fn start(restart: Duration) -> Result<Self> {
        let listener = TcpListener::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .context("bind loopback gateway web port")?;
        let address = listener.local_addr()?;
        let state = Arc::new(State {
            parameters: Mutex::new(Parameters::bench()),
            status: Status::bench(),
            restart,
            restarting_until: Mutex::new(None),
            ignore_saves: AtomicBool::new(false),
            ignore_restarts: AtomicBool::new(false),
        });
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            loop {
                let stream = match listener.accept().await {
                    Ok((stream, _)) => stream,
                    Err(error) => {
                        warn!(%error, "simulated gateway web port stopped");
                        return;
                    }
                };
                let state = Arc::clone(&task_state);
                tokio::spawn(async move {
                    if let Err(error) = state.serve(stream).await {
                        debug!(
                            error = format_args!("{error:#}"),
                            "simulated gateway request"
                        );
                    }
                });
            }
        });
        debug!(%address, "started simulated gateway web port");
        Ok(Self {
            address,
            state,
            task,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn parameters(&self) -> Parameters {
        self.state.parameters().clone()
    }

    /// Answers saves without storing them.
    pub fn ignore_saves(&self, ignore: bool) {
        self.state.ignore_saves.store(ignore, Ordering::Relaxed);
    }

    /// Drops restart requests without restarting.
    pub fn ignore_restarts(&self, ignore: bool) {
        self.state.ignore_restarts.store(ignore, Ordering::Relaxed);
    }
}

impl State {
    fn parameters(&self) -> MutexGuard<'_, Parameters> {
        self.parameters
            .lock()
            .expect("simulated gateway mutex poisoned")
    }

    fn restarting_until(&self) -> MutexGuard<'_, Option<Instant>> {
        self.restarting_until
            .lock()
            .expect("simulated gateway mutex poisoned")
    }

    async fn serve(&self, mut stream: TcpStream) -> Result<()> {
        if self
            .restarting_until()
            .is_some_and(|until| Instant::now() < until)
        {
            return Ok(());
        }
        let request = time::timeout(REQUEST_TIMEOUT, read_request(&mut stream))
            .await
            .context("request timed out")??;
        let response = match self.reply(&request) {
            Reply::Page(body) => {
                format!("HTTP/1.0 200 OK\r\nContent-type: text/html\r\n\r\n{body}")
            }
            Reply::Unauthorized => {
                "HTTP/1.0 401 Unauthorized\r\nWWW-Authenticate: Basic realm=\"\"\r\n\r\n".to_owned()
            }
            Reply::NotFound => "HTTP/1.0 404 File not found\r\n\r\n".to_owned(),
            Reply::Silence => return Ok(()),
        };
        stream.write_all(response.as_bytes()).await?;
        stream.shutdown().await?;
        Ok(())
    }

    fn reply(&self, request: &str) -> Reply {
        let mut lines = request.lines();
        let Some(path) = lines
            .next()
            .and_then(|line| line.strip_prefix("GET "))
            .and_then(|line| line.split(' ').next())
        else {
            return Reply::NotFound;
        };
        let authorized = lines.any(|line| {
            line.split_once(':').is_some_and(|(name, value)| {
                name.eq_ignore_ascii_case("authorization") && value.trim() == BENCH_AUTHORIZATION
            })
        });
        if !authorized {
            return Reply::Unauthorized;
        }
        if path == RESTART_PATH {
            if !self.ignore_restarts.load(Ordering::Relaxed) {
                *self.restarting_until() = Some(Instant::now() + self.restart);
            }
            return Reply::Silence;
        }
        if path == STATUS_PATH {
            return Reply::Page(self.status.render());
        }
        let (file, query) = path.split_once('?').unwrap_or((path, ""));
        for page in Page::ALL {
            if file == page.path() {
                return Reply::Page(self.parameters().page_html(page));
            }
            if file == format!("/{page}.cgi") {
                if !self.ignore_saves.load(Ordering::Relaxed) {
                    self.parameters().save(page, query);
                }
                return Reply::Page("saved".to_owned());
            }
        }
        Reply::NotFound
    }
}

/// The request line and headers.
async fn read_request(stream: &mut TcpStream) -> Result<String> {
    let mut request = Vec::new();
    let mut buffer = [0; 512];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        let read = stream.read(&mut buffer).await?;
        anyhow::ensure!(read > 0, "connection closed mid-request");
        request.extend_from_slice(&buffer[..read]);
        anyhow::ensure!(request.len() <= MAX_REQUEST, "request too long");
    }
    Ok(String::from_utf8_lossy(&request).into_owned())
}

impl Drop for WebSimulator {
    fn drop(&mut self) {
        self.task.abort();
    }
}
