//! A loopback stand-in for the Waveshare gateway's UDP management port, starting from the bench
//! gateway's parameters. Like the hardware, it never replies to a write: it applies one that
//! carries its device ID, then stays silent while it restarts.

use std::{
    net::{IpAddr, Ipv4Addr, SocketAddr},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use plestev_devices::gateway::waveshare::{Block, Packet};
use tokio::{net::UdpSocket, task::JoinHandle, time::Instant};
use tracing::{debug, warn};

/// How long the bench gateway stops answering after a write.
pub const BENCH_RESTART: Duration = Duration::from_millis(2600);

struct State {
    block: Mutex<Block>,
    restart: Duration,
    restarting_until: Mutex<Option<Instant>>,
    drop_writes: AtomicBool,
}

pub struct ManagementSimulator {
    address: SocketAddr,
    state: Arc<State>,
    task: JoinHandle<()>,
}

impl ManagementSimulator {
    /// `restart` is how long the gateway stays silent after applying a write.
    pub async fn start(restart: Duration) -> Result<Self> {
        let socket = UdpSocket::bind(SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0))
            .await
            .context("bind loopback gateway management port")?;
        let address = socket.local_addr()?;
        let state = Arc::new(State {
            block: Mutex::new(Block::bench()),
            restart,
            restarting_until: Mutex::new(None),
            drop_writes: AtomicBool::new(false),
        });
        let task_state = Arc::clone(&state);
        let task = tokio::spawn(async move {
            let mut buffer = [0; 1500];
            loop {
                let (len, peer) = match socket.recv_from(&mut buffer).await {
                    Ok(received) => received,
                    Err(error) => {
                        warn!(%error, "simulated gateway management port stopped");
                        return;
                    }
                };
                let Some(reply) =
                    Packet::decode(&buffer[..len]).and_then(|request| task_state.answer(request))
                else {
                    continue;
                };
                if let Err(error) = socket.send_to(&reply.encode(), peer).await {
                    warn!(%error, %peer, "simulated gateway could not reply");
                }
            }
        });
        debug!(%address, "started simulated gateway management port");
        Ok(Self {
            address,
            state,
            task,
        })
    }

    pub fn address(&self) -> SocketAddr {
        self.address
    }

    pub fn block(&self) -> Block {
        self.state.block().clone()
    }

    /// Loses every write, as if the packet never arrived.
    pub fn drop_writes(&self, drop: bool) {
        self.state.drop_writes.store(drop, Ordering::Relaxed);
    }

    /// Replaces the parameters, for example to require a key for changes.
    pub fn set_block(&self, block: Block) {
        *self.state.block() = block;
    }
}

impl State {
    fn block(&self) -> std::sync::MutexGuard<'_, Block> {
        self.block.lock().expect("simulated gateway mutex poisoned")
    }

    fn restarting_until(&self) -> std::sync::MutexGuard<'_, Option<Instant>> {
        self.restarting_until
            .lock()
            .expect("simulated gateway mutex poisoned")
    }

    fn answer(&self, request: Packet) -> Option<Packet> {
        let mut restarting_until = self.restarting_until();
        if restarting_until.is_some_and(|until| Instant::now() < until) {
            return None;
        }
        let mut block = self.block();
        match request {
            Packet::Search => Some(Packet::Parameters(block.clone())),
            Packet::Write(new)
                if new.device_id() == block.device_id()
                    && !self.drop_writes.load(Ordering::Relaxed) =>
            {
                *block = new;
                *restarting_until = Some(Instant::now() + self.restart);
                None
            }
            Packet::Write(_) | Packet::Parameters(_) => None,
        }
    }
}

impl Drop for ManagementSimulator {
    fn drop(&mut self) {
        self.task.abort();
    }
}
